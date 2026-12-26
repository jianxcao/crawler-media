mod builders;
mod download_ops;
mod image_delivery;
mod startup;
mod subscribe_reservation;
mod weak;
pub(crate) use download_ops::{DownloaderDeliveryGuard, InFlightDownloadOpGuard};
pub use startup::ApiStateBootstrapOptions;
pub use subscribe_reservation::ApiStateError;
pub(crate) use subscribe_reservation::SubscribeDeletionReservation;
use subscribe_reservation::{open_jobs, seed_jobs};
pub(crate) use weak::WeakApiState;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use downloader::Downloader;
use indexer::{Fetcher, Indexer, RegistrySnapshot};
use parking_lot::Mutex;

use super::query_phase::{QueryPhaseSnapshot, QueryPhaseTotals};
use crate::Store;
use crate::catalog::Catalog;
use crate::poster_fetch::PosterFetch;
use crate::store::StoreError;
use crate::system_logs::LogBuffer;
use domain::{SubscribeId, UserId};

/// Production Library reader capacity.
pub(crate) const STORE_READERS: usize = 8;

#[derive(Clone)]
pub struct ApiState {
    pub(crate) store: Arc<Store>,
    pub(crate) library_reads: Arc<store::ReaderPool>,
    /// Shared database writers, acquired only at the mutation seam.
    pub(crate) writers: Arc<store::Writers>,
    /// 两套登录协议共用的 offlock 密码校验与 CAS 签发服务。
    pub(crate) password_login: Arc<crate::password_login::PasswordLogin>,
    /// 有界 blocking 预算：owned 快照上的 stat/catalog 计算准入（生产默认 8）。
    pub http_work: Arc<crate::blocking_budget::BlockingBudget>,
    /// Background chapter IO must not consume foreground playback write capacity.
    pub(crate) chapter_work: Arc<crate::blocking_budget::BlockingBudget>,
    pub(crate) discover_work: Arc<crate::http::discover::Executor>,
    /// 搜索有界 blocking 预算（默认 4）。
    pub search_work: Arc<crate::blocking_budget::BlockingBudget>,
    /// 后台季详情网络补全独立准入，不占用前台标题搜索容量（默认 2）。
    pub(crate) season_enrichment_work: Arc<crate::blocking_budget::BlockingBudget>,
    /// 文件目录浏览有界 blocking 预算（默认 2）。
    pub fs_work: Arc<crate::blocking_budget::BlockingBudget>,
    /// Cached native artwork reads cannot queue behind maintenance filesystem IO.
    pub(crate) artwork_reads: Arc<crate::blocking_budget::BlockingBudget>,
    /// Bounded queue-isolated budget for local SQLite Jobs snapshot reads.
    pub(crate) jobs_read_work: Arc<crate::blocking_budget::BlockingBudget>,
    /// Instance-owned coalesced Browser reconciliation; no global registry.
    pub(crate) browser_reconcile: Arc<crate::http::browser_settings::ReconcileCoordinator>,
    /// 后台背景图独立准入，按最终目标路径单飞；不占用交互式请求预算。
    pub(crate) backdrop_enrichment: Arc<crate::backdrop_enrichment::BackdropEnrichment>,
    /// notify 发送 seam（生产为显式超时的 HTTP 实现；测试可注入阻塞实现）。
    pub(crate) notify_transport: Arc<dyn crate::NotifyTransport>,
    /// 宿主统一通知与消息中枢。
    pub(crate) notifications: Arc<crate::notifications::NotificationHub>,
    /// 共享 single-flight 字幕交付（生产默认并发 2、受控 ffmpeg runner）。
    pub(crate) subtitle_delivery: Arc<crate::subtitle_delivery::SubtitleDelivery>,
    /// 浏览路径的只读文件访问（NFO / stat）；生产直接读磁盘，测试可注入阻塞实现。
    pub(crate) file_stats: Arc<dyn crate::file_stat_read::FileStatRead>,
    /// 文件系统观察 seam（verify / prune / watcher）；生产默认真实实现，测试可注入。
    pub(crate) library_files: Arc<dyn crate::library_presence::LibraryFileRead>,
    pub(crate) theintrodb_negative: Arc<crate::theintrodb_lookup::NegativeCache>,
    pub(crate) theintrodb_factory: Arc<dyn crate::theintrodb_lookup::ClientFactory>,
    pub(crate) theintrodb_inflight: Arc<crate::theintrodb_lookup::InFlight>,
    pub(crate) chapter_probe: Arc<dyn crate::marker_resolver::ChapterProbe>,
    /// 播放时钟 seam（生产为真实系统毫秒时钟；测试可注入假时钟）。
    pub(crate) playback_clock: Arc<dyn crate::playback_events::PlaybackClock>,
    /// 进程内共享的任务计数 watcher（所有 SSE 连接共用一个 poller）。
    /// 扫描操作协调器（持久单飞与并发控制）。
    pub scan_coordinator: Arc<crate::scan_operations::ScanCoordinator>,
    pub job_updates: Arc<crate::job_updates::JobUpdates>,
    /// Library 封面渲染与版本化发布（生产默认真实渲染器，测试可注入）。
    pub(crate) cover_service: Arc<crate::library_cover_service::LibraryCoverService>,
    pub(crate) library_work: Arc<crate::library_lifecycle::LibraryWorkRegistry>,
    pub(crate) strm_transitions: Arc<crate::strm_transition::TransitionOwners>,
    pub jobs: Arc<crate::JobsWriter>,
    pub(crate) jobs_readers: Arc<store::ReaderPool>,
    /// 后台 job_loop 控制（停止意图与正在运行的 blocking worker 跟踪）。
    pub(crate) job_loop_control: Arc<crate::job_loop::JobLoopControl>,
    /// H-1: false while another instance holds the data-directory lease.
    /// Background writers stop and manual write endpoints answer 409.
    pub(crate) instance_writable: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) writable_startup_done: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) runtime_workers_started: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) deferred_bootstrap:
        Arc<Mutex<Option<crate::bootstrap_credentials::AdminBootstrapAction>>>,
    /// L5: 维护期写门禁——关闸时前台写入口立刻 503 + `Retry-After`，
    /// 不在 SQLite busy 上耗 5 秒（与只读的 409 分开）。
    pub(crate) write_gate: Arc<crate::write_gate::WriteGate>,
    /// 数据库维护执行器（生产为真实 SQLite；测试可注入阻塞/报错的假实现）。
    pub(crate) maintenance_executor: Arc<dyn crate::maintenance::DatabaseExecutor>,
    /// 进程内维护互斥：`concurrency_key` 只防同一 def 重叠，这里覆盖不同维护 def。
    pub(crate) maintenance_lock: Arc<Mutex<()>>,
    /// Job attempts still executing in this process; protects them from timeout recovery.
    pub(crate) media_refs_retry_at: Arc<Mutex<(u64, Option<std::time::Instant>)>>,
    pub(crate) subscribe_cleanup_cursor: Arc<Mutex<Option<domain::SubscribeId>>>,
    pub(crate) subscribe_jobs_cursor: Arc<Mutex<Option<domain::SubscribeId>>>,
    pub(crate) subscribe_completion_sweep: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) subscribe_coverage_sweep: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) active_job_attempts: Arc<Mutex<HashMap<domain::JobId, jobs::Job>>>,
    pub(crate) job_attempt_coordinator: Arc<Mutex<()>>,
    /// Serializes a Subscribe pause/update against a worker's final add step.
    subscribe_guards: Arc<Mutex<HashMap<SubscribeId, Weak<Mutex<()>>>>>,
    pub(crate) active_transfers: Arc<Mutex<std::collections::HashSet<SubscribeId>>>,
    /// Wake deletion waiters after a round finishes recording its external effects.
    pub(crate) subscribe_round_finished: Arc<tokio::sync::Notify>,
    /// Deletion reservations prevent workers and manual triggers from starting
    /// new work while asynchronous cleanup runs without holding a sync guard.
    deleting_subscribes: Arc<Mutex<HashSet<SubscribeId>>>,
    /// In-flight manual admit operations keyed by `(subscribe_id, enclosure)`.
    pub(crate) manual_admit_inflight: Arc<Mutex<HashSet<(SubscribeId, String)>>>,
    /// Active in-process `DownloadService::submit_sync` operations guarded from
    /// concurrent `Submitting` crash-recovery ticks.
    pub(crate) in_flight_download_ops: Arc<Mutex<HashMap<String, usize>>>,
    /// Per-downloader delivery/delete mutual exclusion registry.
    pub(crate) downloader_admissions:
        Arc<Mutex<HashMap<domain::DownloaderId, download_ops::DownloaderAdmissionState>>>,
    pub(crate) jellyfin_server_id: Arc<String>,
    pub(crate) indexer: Arc<Indexer>,
    pub(crate) downloader: Arc<dyn Downloader>,
    pub(crate) torrent_payload_fetcher:
        Arc<dyn crate::download_service::fetcher::TorrentPayloadFetcher>,
    pub(crate) catalog: Arc<dyn Catalog>,
    /// Parsed country and language tables for this process.
    pub(crate) configuration_memory: Arc<crate::configuration_memory::ConfigurationMemory>,
    pub(crate) similar_reads: Arc<crate::similar_reads::SimilarReads>,
    pub(super) scan_catalog: Arc<
        Mutex<(
            Arc<dyn Catalog>,
            Arc<dyn crate::media_posters::MediaPosterSource>,
        )>,
    >,
    pub(crate) poster_fetch: Arc<dyn PosterFetch>,
    /// Fanart cache connection opened once per service lifetime (C03).
    pub(crate) fanart_cache: Arc<std::sync::OnceLock<Arc<media::cache::CatalogCache>>>,
    pub(crate) media_posters: Arc<dyn crate::media_posters::MediaPosterSource>,
    /// Remote artwork delivery shares one cache, fill registry and admission gate.
    pub(crate) image_delivery: Arc<crate::http::image_proxy::ImageProxy>,
    pub log_buffer: LogBuffer,
    pub obscura: Arc<crate::obscura_manager::ObscuraManager>,
    pub browser: Arc<indexer::Browser>,
    /// 异步媒体探测队列（streamdetails + 声纹指纹后台采集）。
    pub probe: Arc<crate::probe_manager::ProbeManager>,
    /// 插件命令/任务/效果协调服务。
    pub(crate) plugins: Arc<crate::plugins::PluginService>,
    pub(crate) self_listen: Option<SocketAddr>,
    pub(crate) indexer_overlay_dir: Option<PathBuf>,
    pub(crate) plugin_http_policy_override: Option<net_guard::TargetPolicy>,
    pub(crate) admin_trusted_plugins: HashSet<String>,
    /// 持久章节帧义务的有界派发服务（2 进程 / 64 ID 窗口）。
    pub(crate) chapter_frames: Arc<crate::chapter_frame_service::ChapterFrameService>,
    /// Protocol references selected for Jellyfin pages.
    pub(crate) jellyfin_candidates: Arc<std::sync::atomic::AtomicUsize>,
    /// Jellyfin 选择里真正构建了重元数据（tracks/chapters/NFO/stat）的条目数：
    /// 证明只有选中的那一页被 enrich。
    pub(crate) jellyfin_heavy_items: Arc<std::sync::atomic::AtomicUsize>,
    /// Files, coverage units, Media and Playback rows captured for selected pages.
    pub(crate) jellyfin_hydrated_rows: Arc<std::sync::atomic::AtomicUsize>,
    query_phase_totals: Arc<QueryPhaseTotals>,
    /// Deterministic seam between protocol selection and selected fact capture.
    pub(crate) protocol_selection_barrier:
        Option<Arc<dyn Fn(&domain::ProtocolItemPage) + Send + Sync>>,
    pub(crate) library_header_barrier: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) library_read_stage_barrier: Option<Arc<dyn Fn(&'static str) + Send + Sync>>,
    /// 测试 seam：统计计算在计划收集与 totals 读取之间的屏障（生产为 `None`）。
    pub statistics_phase_barrier: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 测试 seam：声纹设置写完 app.db 后触发的屏障（生产为 `None`）。
    pub(crate) fingerprint_settings_after_write_barrier:
        Option<Arc<dyn Fn(usize, bool) + Send + Sync>>,
    /// 测试 seam：声纹取消事务提交后、中止活动任务前触发的屏障（生产为 `None`）。
    pub(crate) fingerprint_cancel_after_write_barrier: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 测试 seam：提交发布后、回滚写入 `Unproven` 意图前触发的屏障（生产为 `None`）。
    pub(crate) rollback_before_stage_barrier: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 测试 seam：admit 重放读取操作后、补建 pending 前触发的屏障（生产为 `None`）。
    pub(crate) admit_replay_before_pending_barrier: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn apply_admin_bootstrap(
    store: &Store,
    action: crate::bootstrap_credentials::AdminBootstrapAction,
) -> Result<(), StoreError> {
    let user_id = UserId::from_str(crate::bootstrap_credentials::STATIC_ADMIN_UUID_STR)
        .map_err(StoreError::from)?;
    match action {
        crate::bootstrap_credentials::AdminBootstrapAction::Seed {
            password,
            cli_token,
        } => {
            store.seed_admin_with_credentials(user_id, &password, &cli_token)?;
        }
        crate::bootstrap_credentials::AdminBootstrapAction::Keep { cli_token } => {
            let _ = store.force_admin_role(user_id);
            store.register_current_cli_token(user_id, &cli_token)?;
        }
    }
    Ok(())
}

impl ApiState {
    pub fn with_theintrodb_factory(
        mut self,
        factory: Arc<dyn crate::theintrodb_lookup::ClientFactory>,
    ) -> Self {
        self.theintrodb_factory = factory;
        self
    }

    pub fn with_chapter_probe(
        mut self,
        probe: Arc<dyn crate::marker_resolver::ChapterProbe>,
    ) -> Self {
        self.chapter_probe = probe;
        self
    }

    /// Source clients share this application's Cache writer and readonly pool.
    pub fn catalog_cache(
        &self,
        source: media::response_cache::CacheSource,
    ) -> media::cache::CatalogCache {
        media::cache::CatalogCache::with_backend(
            Arc::new(crate::catalog_storage::StoreCache(self.store.clone())),
            source,
            0,
        )
    }

    pub(crate) fn fanart_cache(&self) -> Arc<media::cache::CatalogCache> {
        self.fanart_cache
            .get_or_init(|| {
                Arc::new(self.catalog_cache(media::response_cache::CacheSource::Fanart))
            })
            .clone()
    }

    pub fn new<F>(
        store: Store,
        token: String,
        snapshot: Arc<RegistrySnapshot>,
        fetcher: Arc<F>,
        downloader: Arc<dyn Downloader>,
    ) -> Result<Self, ApiStateError>
    where
        F: Fetcher + 'static,
    {
        let store = Arc::new(store);
        Self::new_arc(store, token, snapshot, fetcher, downloader)
    }

    /// Variant that takes the Store already shared through Arc, so
    /// callers can share it with runtime-configurable clients (e.g. TMDB).
    pub fn new_arc<F>(
        store: Arc<Store>,
        token: String,
        snapshot: Arc<RegistrySnapshot>,
        fetcher: Arc<F>,
        downloader: Arc<dyn Downloader>,
    ) -> Result<Self, ApiStateError>
    where
        F: Fetcher + 'static,
    {
        Self::new_arc_with_admin_password(store, token, None, snapshot, fetcher, downloader)
    }

    pub fn new_arc_with_admin_password<F>(
        store: Arc<Store>,
        token: String,
        admin_password: Option<String>,
        snapshot: Arc<RegistrySnapshot>,
        fetcher: Arc<F>,
        downloader: Arc<dyn Downloader>,
    ) -> Result<Self, ApiStateError>
    where
        F: Fetcher + 'static,
    {
        let mode = if admin_password.is_some() {
            crate::bootstrap_credentials::BootstrapMode::Production
        } else {
            crate::bootstrap_credentials::BootstrapMode::TestFixture
        };
        let action = crate::bootstrap_credentials::prepare_admin_credentials(
            &store.as_ref(),
            &token,
            admin_password.as_deref(),
            mode,
        )
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;

        Self::new_arc_with_admin_bootstrap(store, snapshot, fetcher, downloader, action)
    }

    pub fn new_arc_with_admin_bootstrap_writable<F>(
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
                ..Default::default()
            },
        )
    }

    pub fn new_arc_with_bootstrap_options<F>(
        store: Arc<Store>,
        snapshot: Arc<RegistrySnapshot>,
        fetcher: Arc<F>,
        downloader: Arc<dyn Downloader>,
        action: crate::bootstrap_credentials::AdminBootstrapAction,
        opts: ApiStateBootstrapOptions,
    ) -> Result<Self, ApiStateError>
    where
        F: Fetcher + 'static,
    {
        let deferred_action = if opts.initial_writable {
            apply_admin_bootstrap(store.as_ref(), action)?;
            None
        } else {
            Some(action)
        };
        startup::assemble_api_state(store, snapshot, fetcher, downloader, deferred_action, opts)
    }

    pub fn new_arc_with_admin_bootstrap<F>(
        store: Arc<Store>,
        snapshot: Arc<RegistrySnapshot>,
        fetcher: Arc<F>,
        downloader: Arc<dyn Downloader>,
        action: crate::bootstrap_credentials::AdminBootstrapAction,
    ) -> Result<Self, ApiStateError>
    where
        F: Fetcher + 'static,
    {
        Self::new_arc_with_admin_bootstrap_writable(
            store, snapshot, fetcher, downloader, action, true,
        )
    }

    pub fn with_log_buffer(mut self, log_buffer: LogBuffer) -> Self {
        self.log_buffer = log_buffer;
        self
    }
    pub fn with_library_file_read(
        mut self,
        files: Arc<dyn crate::library_presence::LibraryFileRead>,
    ) -> Self {
        self.library_files = files;
        self
    }
    /// Replace the chapter frame renderer (tests inject a gated fake; no ffmpeg).
    pub fn with_chapter_frame_runner(
        mut self,
        runner: Arc<dyn crate::chapter_frame_service::ChapterFrameRunner>,
    ) -> Self {
        let service = Arc::new(
            crate::chapter_frame_service::ChapterFrameService::with_runner(
                self.store.clone(),
                self.library_work.clone(),
                runner,
            ),
        );
        self.chapter_frames.abort();
        self.probe.set_chapter_frames(service.clone());
        self.chapter_frames = service;
        self
    }

    /// Replace media engines while preserving the production Library/frame wiring.
    pub fn with_probe_engines(
        mut self,
        matcher: Arc<dyn marker::FingerprintEngine>,
        capture: Arc<dyn marker::FingerprintCaptureEngine>,
        tracks: Arc<dyn crate::probe_manager::TracksProbe>,
    ) -> Result<Self, ApiStateError> {
        let paused = self.probe.background_is_paused();
        let probe = crate::probe_manager::ProbeManager::with_engines_paused(
            self.store.clone(),
            matcher,
            capture,
            paused,
        )?
        .with_tracks_probe(tracks);
        probe.set_library_registry(self.library_work.clone());
        probe.set_chapter_frames(self.chapter_frames.clone());
        self.probe = Arc::new(probe);
        Ok(self)
    }

    pub fn chapter_frames(&self) -> Arc<crate::chapter_frame_service::ChapterFrameService> {
        self.chapter_frames.clone()
    }
    pub fn with_playback_clock(
        mut self,
        clock: Arc<dyn crate::playback_events::PlaybackClock>,
    ) -> Self {
        self.playback_clock = clock;
        self
    }

    /// 替换密码登录服务（测试注入阻塞/观测引擎；生产默认 Argon2、并发 2）。
    pub fn with_password_login(
        mut self,
        service: Arc<crate::password_login::PasswordLogin>,
    ) -> Self {
        self.password_login = service;
        self
    }

    /// 替换 blocking 预算（测试注入小并发以观察准入/超时行为）。
    pub fn with_http_work(mut self, budget: Arc<crate::blocking_budget::BlockingBudget>) -> Self {
        self.http_work = budget.clone();
        self.notifications = Arc::new(
            crate::notifications::NotificationHub::new(
                self.store.clone(),
                self.media_posters.clone(),
                budget,
                self.self_listen,
                self.instance_writable.clone(),
                self.notify_transport.clone(),
            )
            .with_write_gate(self.write_gate.clone()),
        );
        self.sync_plugin_host_deps();
        self.refresh_notifications_runtime(true);
        self
    }

    /// A one-reader fixture makes pool saturation observable through the Router.
    pub fn with_library_read_pool_size(self, size: NonZeroUsize) -> Result<Self, StoreError> {
        self.store
            .configure_reader_pool_size(store::Db::Library, size)?;
        Ok(self)
    }

    #[doc(hidden)]
    pub fn with_library_read_progress_observer(
        self,
        observer: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        self.library_reads
            .set_query_progress_observer(Some(observer));
        self
    }

    pub fn close_library_reads(&self) {
        self.library_reads.close();
    }

    #[doc(hidden)]
    pub fn library_read_pool_weak(&self) -> Weak<store::ReaderPool> {
        Arc::downgrade(&self.library_reads)
    }

    pub fn with_browser(mut self, browser: Arc<indexer::Browser>) -> Self {
        self.browser = browser;
        self.sync_plugin_host_deps();
        self
    }

    pub fn with_self_listen(mut self, addr: SocketAddr) -> Self {
        self.self_listen = Some(addr);
        self.notifications.set_self_listen(Some(addr));
        self.sync_plugin_host_deps();
        self.refresh_notifications_runtime(false);
        self
    }

    pub fn with_indexer_overlay_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.indexer_overlay_dir = Some(dir.into());
        if self.instance_writable() {
            crate::plugins::sync_registry_snapshot_on_startup(&self);
        }
        self
    }

    pub fn with_plugin_http_policy_override(mut self, policy: net_guard::TargetPolicy) -> Self {
        self.plugin_http_policy_override = Some(policy);
        self.sync_plugin_host_deps();
        self
    }

    pub fn with_admin_trusted_plugins<I, S>(mut self, ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.admin_trusted_plugins = ids.into_iter().map(Into::into).collect();
        self.sync_plugin_host_deps();
        self
    }

    pub(crate) fn sync_plugin_host_deps(&self) {
        self.plugins
            .ports()
            .bind_deps(crate::plugins::HostDeps::from_state(self));
    }

    pub(crate) fn refresh_notifications_runtime(&self, hub_replaced: bool) {
        if !self
            .runtime_workers_started
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let hub = self.notifications.clone();
        let pairing = hub.pairing().clone();
        let interactive_router = Arc::new(crate::notifications::InteractiveRouter::new(
            crate::notifications::interactive::defaults::default_interactive_deps(
                self.clone(),
                pairing,
            ),
        ));
        hub.set_interactive_router(interactive_router);
        if hub_replaced && self.instance_writable() && tokio::runtime::Handle::try_current().is_ok()
        {
            tokio::spawn(async move {
                hub.start_all().await;
            });
        }
    }

    /// 替换浏览文件访问 seam（测试注入阻塞实现以证明 NFO/stat 不在 Store 锁内）。
    pub fn with_file_stat_read(
        mut self,
        files: Arc<dyn crate::file_stat_read::FileStatRead>,
    ) -> Self {
        self.file_stats = files;
        self
    }

    /// 替换 Jellyfin 选择计数 seam（测试注入自有计数器以观察候选/重元数据条数）。
    pub fn with_jellyfin_work_counters(
        mut self,
        candidates: Arc<std::sync::atomic::AtomicUsize>,
        heavy_items: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.jellyfin_candidates = candidates;
        self.jellyfin_heavy_items = heavy_items;
        self
    }

    /// Jellyfin normal pages' selected references (NextUp keeps its own candidate count).
    pub fn jellyfin_candidates(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        self.jellyfin_candidates.clone()
    }

    /// Jellyfin 选择构建过重元数据的条目数。
    pub fn jellyfin_heavy_items(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        self.jellyfin_heavy_items.clone()
    }

    pub fn jellyfin_hydrated_rows(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        self.jellyfin_hydrated_rows.clone()
    }

    pub fn query_phase_snapshot(&self) -> QueryPhaseSnapshot {
        self.query_phase_totals.snapshot()
    }

    pub(crate) fn record_query_phase(&self, phase: &'static str, duration: Duration) {
        self.query_phase_totals.record(phase, duration);
    }

    pub fn with_protocol_selection_barrier(
        mut self,
        barrier: Arc<dyn Fn(&domain::ProtocolItemPage) + Send + Sync>,
    ) -> Self {
        self.protocol_selection_barrier = Some(barrier);
        self
    }

    #[doc(hidden)]
    pub fn with_library_header_barrier(mut self, barrier: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.library_header_barrier = Some(barrier);
        self
    }

    #[doc(hidden)]
    pub fn with_library_read_stage_barrier(
        mut self,
        barrier: Arc<dyn Fn(&'static str) + Send + Sync>,
    ) -> Self {
        self.library_read_stage_barrier = Some(barrier);
        self
    }

    #[doc(hidden)]
    pub fn with_fingerprint_settings_after_write_barrier(
        mut self,
        barrier: Arc<dyn Fn(usize, bool) + Send + Sync>,
    ) -> Self {
        self.fingerprint_settings_after_write_barrier = Some(barrier);
        self
    }

    #[doc(hidden)]
    pub fn with_fingerprint_cancel_after_write_barrier(
        mut self,
        barrier: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        self.fingerprint_cancel_after_write_barrier = Some(barrier);
        self
    }

    /// 替换 notify 发送实现（测试注入阻塞实现以验证预算准入）。
    pub fn with_notify_transport(mut self, transport: Arc<dyn crate::NotifyTransport>) -> Self {
        self.notify_transport = transport.clone();
        self.notifications = Arc::new(
            crate::notifications::NotificationHub::new(
                self.store.clone(),
                self.media_posters.clone(),
                self.http_work.clone(),
                self.self_listen,
                self.instance_writable.clone(),
                transport,
            )
            .with_write_gate(self.write_gate.clone()),
        );
        self.sync_plugin_host_deps();
        self.refresh_notifications_runtime(true);
        self
    }

    pub fn notifications(&self) -> &Arc<crate::notifications::NotificationHub> {
        &self.notifications
    }

    pub fn with_notifications(mut self, hub: Arc<crate::notifications::NotificationHub>) -> Self {
        self.notifications = hub;
        self.notifications.set_write_gate(self.write_gate.clone());
        self.sync_plugin_host_deps();
        self.refresh_notifications_runtime(true);
        self
    }

    /// 替换字幕交付服务（测试注入 FakeRunner 与并发上限）。
    pub fn with_subtitle_delivery(
        mut self,
        service: Arc<crate::subtitle_delivery::SubtitleDelivery>,
    ) -> Self {
        self.subtitle_delivery = service;
        self
    }

    /// 替换任务计数 watcher（测试注入以观察共享 poller 生命周期）。
    pub fn with_job_updates(mut self, updates: Arc<crate::job_updates::JobUpdates>) -> Self {
        self.job_updates = updates;
        self
    }

    /// 封面服务（渲染 + revision CAS 发布）。
    pub fn cover_service(&self) -> &Arc<crate::library_cover_service::LibraryCoverService> {
        &self.cover_service
    }

    /// 替换封面服务（测试注入 gate 渲染器以验证 CAS 发布协议）。
    pub fn with_cover_service(
        mut self,
        service: Arc<crate::library_cover_service::LibraryCoverService>,
    ) -> Self {
        self.cover_service = service;
        self
    }

    pub fn jellyfin_server_id(&self) -> &str {
        self.jellyfin_server_id.as_str()
    }

    pub fn store(&self) -> Arc<Store> {
        self.store.clone()
    }

    pub fn indexer(&self) -> &Arc<Indexer> {
        &self.indexer
    }

    pub fn jobs_readers(&self) -> Arc<store::ReaderPool> {
        self.jobs_readers.clone()
    }

    pub fn jobs(&self) -> Arc<crate::JobsWriter> {
        self.jobs.clone()
    }

    /// H-1: whether this instance currently owns the data directory.
    pub fn instance_writable(&self) -> bool {
        self.instance_writable
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[doc(hidden)]
    pub fn with_instance_writable(self, writable: bool) -> Self {
        self.instance_writable
            .store(writable, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// H-1: 409 for write endpoints while another instance holds the lease.
    pub(crate) fn require_writable(&self) -> Result<(), axum::response::Response> {
        if self.instance_writable() {
            return Ok(());
        }
        Err(crate::http::err(
            axum::http::StatusCode::CONFLICT,
            "instance.read_only",
            "数据目录由另一个实例占用，本实例为只读模式",
        ))
    }

    /// L5: 维护期写门禁（维护任务关闸、前台写入口 `admit()`）。
    pub fn write_gate(&self) -> Arc<crate::write_gate::WriteGate> {
        self.write_gate.clone()
    }

    /// L5: 维护关闸期间的写请求 → 503 + `Retry-After`。
    ///
    /// 与只读的 409（`require_writable`）是两个原因，状态码不能合并：
    /// 只读说明「另一个实例在写这个数据目录」，503 说明「本实例正在维护，稍后重试」。
    pub(crate) fn require_write_admitted(&self) -> Result<(), axum::response::Response> {
        self.write_gate
            .admit()
            .map_err(crate::write_gate::busy_response)
    }

    pub fn job_loop_control(&self) -> Arc<crate::job_loop::JobLoopControl> {
        self.job_loop_control.clone()
    }

    /// Library 工作注册表：测试用它取得/释放 lease 以观察重型维护避让。
    pub fn library_work(&self) -> Arc<crate::library_lifecycle::LibraryWorkRegistry> {
        self.library_work.clone()
    }

    pub fn subscribe_guard(&self, id: SubscribeId) -> Arc<Mutex<()>> {
        let mut guards = self.subscribe_guards.lock();
        guards.retain(|_, guard| guard.strong_count() > 0);
        if let Some(guard) = guards.get(&id).and_then(Weak::upgrade) {
            return guard;
        }
        let guard = Arc::new(Mutex::new(()));
        guards.insert(id, Arc::downgrade(&guard));
        guard
    }

    /// Deletion state is read and written while holding `subscribe_guard(id)`.
    pub fn mark_subscribe_deleting(&self, id: SubscribeId) {
        self.deleting_subscribes.lock().insert(id);
    }

    pub fn subscribe_is_deleting(&self, id: SubscribeId) -> bool {
        self.deleting_subscribes.lock().contains(&id)
    }

    pub fn clear_subscribe_deleting(&self, id: SubscribeId) {
        self.deleting_subscribes.lock().remove(&id);
    }

    #[doc(hidden)]
    pub fn library_work_idle_for_test(&self) -> bool {
        self.library_work.is_idle()
    }

    pub fn plugins(&self) -> &Arc<crate::plugins::PluginService> {
        &self.plugins
    }
}
