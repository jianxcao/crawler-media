//! Weak snapshot of `ApiState` so background routers and callbacks never create `Arc` cycles.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use downloader::Downloader;
use indexer::{Browser, Indexer};
use parking_lot::Mutex;

use super::download_ops::DownloaderAdmissionState;
use super::{ApiState, QueryPhaseTotals};
use crate::Store;
use crate::catalog::Catalog;
use crate::poster_fetch::PosterFetch;
use crate::system_logs::LogBuffer;
use domain::{DownloaderId, JobId, SubscribeId};

type ProtocolSelectionBarrier = dyn Fn(&domain::ProtocolItemPage) + Send + Sync;
type UnitBarrier = dyn Fn() + Send + Sync;
type StageBarrier = dyn Fn(&'static str) + Send + Sync;
type FingerprintSettingsBarrier = dyn Fn(usize, bool) + Send + Sync;

#[derive(Clone)]
pub(crate) struct WeakApiState {
    store: Weak<Store>,
    library_reads: Weak<store::ReaderPool>,
    writers: Weak<store::Writers>,
    password_login: Weak<crate::password_login::PasswordLogin>,
    http_work: Weak<crate::blocking_budget::BlockingBudget>,
    chapter_work: Weak<crate::blocking_budget::BlockingBudget>,
    discover_work: Weak<crate::http::discover::Executor>,
    search_work: Weak<crate::blocking_budget::BlockingBudget>,
    season_enrichment_work: Weak<crate::blocking_budget::BlockingBudget>,
    fs_work: Weak<crate::blocking_budget::BlockingBudget>,
    artwork_reads: Weak<crate::blocking_budget::BlockingBudget>,
    jobs_read_work: Weak<crate::blocking_budget::BlockingBudget>,
    browser_reconcile: Weak<crate::http::browser_settings::ReconcileCoordinator>,
    backdrop_enrichment: Weak<crate::backdrop_enrichment::BackdropEnrichment>,
    notify_transport: Weak<dyn crate::NotifyTransport>,
    notifications: Weak<crate::notifications::NotificationHub>,
    subtitle_delivery: Weak<crate::subtitle_delivery::SubtitleDelivery>,
    file_stats: Weak<dyn crate::file_stat_read::FileStatRead>,
    library_files: Weak<dyn crate::library_presence::LibraryFileRead>,
    theintrodb_negative: Weak<crate::theintrodb_lookup::NegativeCache>,
    theintrodb_factory: Weak<dyn crate::theintrodb_lookup::ClientFactory>,
    theintrodb_inflight: Weak<crate::theintrodb_lookup::InFlight>,
    chapter_probe: Weak<dyn crate::marker_resolver::ChapterProbe>,
    playback_clock: Weak<dyn crate::playback_events::PlaybackClock>,
    scan_coordinator: Weak<crate::scan_operations::ScanCoordinator>,
    job_updates: Weak<crate::job_updates::JobUpdates>,
    cover_service: Weak<crate::library_cover_service::LibraryCoverService>,
    library_work: Weak<crate::library_lifecycle::LibraryWorkRegistry>,
    strm_transitions: Weak<crate::strm_transition::TransitionOwners>,
    jobs: Weak<crate::JobsWriter>,
    jobs_readers: Weak<store::ReaderPool>,
    job_loop_control: Weak<crate::job_loop::JobLoopControl>,
    instance_writable: Weak<std::sync::atomic::AtomicBool>,
    writable_startup_done: Weak<std::sync::atomic::AtomicBool>,
    runtime_workers_started: Weak<std::sync::atomic::AtomicBool>,
    deferred_bootstrap: Weak<Mutex<Option<crate::bootstrap_credentials::AdminBootstrapAction>>>,
    write_gate: Weak<crate::write_gate::WriteGate>,
    maintenance_executor: Weak<dyn crate::maintenance::DatabaseExecutor>,
    maintenance_lock: Weak<Mutex<()>>,
    media_refs_retry_at: Weak<Mutex<(u64, Option<std::time::Instant>)>>,
    subscribe_cleanup_cursor: Weak<Mutex<Option<SubscribeId>>>,
    subscribe_jobs_cursor: Weak<Mutex<Option<SubscribeId>>>,
    subscribe_completion_sweep: Weak<std::sync::atomic::AtomicBool>,
    subscribe_coverage_sweep: Weak<std::sync::atomic::AtomicBool>,
    active_job_attempts: Weak<Mutex<HashMap<JobId, jobs::Job>>>,
    job_attempt_coordinator: Weak<Mutex<()>>,
    subscribe_guards: Weak<Mutex<HashMap<SubscribeId, Weak<Mutex<()>>>>>,
    active_transfers: Weak<Mutex<HashSet<SubscribeId>>>,
    subscribe_round_finished: Weak<tokio::sync::Notify>,
    deleting_subscribes: Weak<Mutex<HashSet<SubscribeId>>>,
    manual_admit_inflight: Weak<Mutex<HashSet<(SubscribeId, String)>>>,
    in_flight_download_ops: Weak<Mutex<HashMap<String, usize>>>,
    downloader_admissions: Weak<Mutex<HashMap<DownloaderId, DownloaderAdmissionState>>>,
    jellyfin_server_id: Weak<String>,
    indexer: Weak<Indexer>,
    downloader: Weak<dyn Downloader>,
    torrent_payload_fetcher: Weak<dyn crate::download_service::fetcher::TorrentPayloadFetcher>,
    catalog: Weak<dyn Catalog>,
    configuration_memory: Weak<crate::configuration_memory::ConfigurationMemory>,
    similar_reads: Weak<crate::similar_reads::SimilarReads>,
    scan_catalog: Weak<
        Mutex<(
            Arc<dyn Catalog>,
            Arc<dyn crate::media_posters::MediaPosterSource>,
        )>,
    >,
    poster_fetch: Weak<dyn PosterFetch>,
    fanart_cache: Weak<std::sync::OnceLock<Arc<media::cache::CatalogCache>>>,
    media_posters: Weak<dyn crate::media_posters::MediaPosterSource>,
    image_delivery: Weak<crate::http::image_proxy::ImageProxy>,
    log_buffer: LogBuffer,
    obscura: Weak<crate::obscura_manager::ObscuraManager>,
    browser: Weak<Browser>,
    probe: Weak<crate::probe_manager::ProbeManager>,
    plugins: Weak<crate::plugins::PluginService>,
    self_listen: Option<SocketAddr>,
    indexer_overlay_dir: Option<PathBuf>,
    plugin_http_policy_override: Option<net_guard::TargetPolicy>,
    admin_trusted_plugins: HashSet<String>,
    chapter_frames: Weak<crate::chapter_frame_service::ChapterFrameService>,
    jellyfin_candidates: Weak<std::sync::atomic::AtomicUsize>,
    jellyfin_heavy_items: Weak<std::sync::atomic::AtomicUsize>,
    jellyfin_hydrated_rows: Weak<std::sync::atomic::AtomicUsize>,
    query_phase_totals: Weak<QueryPhaseTotals>,
    protocol_selection_barrier: Option<Weak<ProtocolSelectionBarrier>>,
    library_header_barrier: Option<Weak<UnitBarrier>>,
    library_read_stage_barrier: Option<Weak<StageBarrier>>,
    statistics_phase_barrier: Option<Weak<UnitBarrier>>,
    fingerprint_settings_after_write_barrier: Option<Weak<FingerprintSettingsBarrier>>,
    fingerprint_cancel_after_write_barrier: Option<Weak<UnitBarrier>>,
    rollback_before_stage_barrier: Option<Weak<UnitBarrier>>,
    admit_replay_before_pending_barrier: Option<Weak<UnitBarrier>>,
}

impl WeakApiState {
    pub(crate) fn from_state(state: &ApiState) -> Self {
        Self {
            store: Arc::downgrade(&state.store),
            library_reads: Arc::downgrade(&state.library_reads),
            writers: Arc::downgrade(&state.writers),
            password_login: Arc::downgrade(&state.password_login),
            http_work: Arc::downgrade(&state.http_work),
            chapter_work: Arc::downgrade(&state.chapter_work),
            discover_work: Arc::downgrade(&state.discover_work),
            search_work: Arc::downgrade(&state.search_work),
            season_enrichment_work: Arc::downgrade(&state.season_enrichment_work),
            fs_work: Arc::downgrade(&state.fs_work),
            artwork_reads: Arc::downgrade(&state.artwork_reads),
            jobs_read_work: Arc::downgrade(&state.jobs_read_work),
            browser_reconcile: Arc::downgrade(&state.browser_reconcile),
            backdrop_enrichment: Arc::downgrade(&state.backdrop_enrichment),
            notify_transport: Arc::downgrade(&state.notify_transport),
            notifications: Arc::downgrade(&state.notifications),
            subtitle_delivery: Arc::downgrade(&state.subtitle_delivery),
            file_stats: Arc::downgrade(&state.file_stats),
            library_files: Arc::downgrade(&state.library_files),
            theintrodb_negative: Arc::downgrade(&state.theintrodb_negative),
            theintrodb_factory: Arc::downgrade(&state.theintrodb_factory),
            theintrodb_inflight: Arc::downgrade(&state.theintrodb_inflight),
            chapter_probe: Arc::downgrade(&state.chapter_probe),
            playback_clock: Arc::downgrade(&state.playback_clock),
            scan_coordinator: Arc::downgrade(&state.scan_coordinator),
            job_updates: Arc::downgrade(&state.job_updates),
            cover_service: Arc::downgrade(&state.cover_service),
            library_work: Arc::downgrade(&state.library_work),
            strm_transitions: Arc::downgrade(&state.strm_transitions),
            jobs: Arc::downgrade(&state.jobs),
            jobs_readers: Arc::downgrade(&state.jobs_readers),
            job_loop_control: Arc::downgrade(&state.job_loop_control),
            instance_writable: Arc::downgrade(&state.instance_writable),
            writable_startup_done: Arc::downgrade(&state.writable_startup_done),
            runtime_workers_started: Arc::downgrade(&state.runtime_workers_started),
            deferred_bootstrap: Arc::downgrade(&state.deferred_bootstrap),
            write_gate: Arc::downgrade(&state.write_gate),
            maintenance_executor: Arc::downgrade(&state.maintenance_executor),
            maintenance_lock: Arc::downgrade(&state.maintenance_lock),
            media_refs_retry_at: Arc::downgrade(&state.media_refs_retry_at),
            subscribe_cleanup_cursor: Arc::downgrade(&state.subscribe_cleanup_cursor),
            subscribe_jobs_cursor: Arc::downgrade(&state.subscribe_jobs_cursor),
            subscribe_completion_sweep: Arc::downgrade(&state.subscribe_completion_sweep),
            subscribe_coverage_sweep: Arc::downgrade(&state.subscribe_coverage_sweep),
            active_job_attempts: Arc::downgrade(&state.active_job_attempts),
            job_attempt_coordinator: Arc::downgrade(&state.job_attempt_coordinator),
            subscribe_guards: Arc::downgrade(&state.subscribe_guards),
            active_transfers: Arc::downgrade(&state.active_transfers),
            subscribe_round_finished: Arc::downgrade(&state.subscribe_round_finished),
            deleting_subscribes: Arc::downgrade(&state.deleting_subscribes),
            manual_admit_inflight: Arc::downgrade(&state.manual_admit_inflight),
            in_flight_download_ops: Arc::downgrade(&state.in_flight_download_ops),
            downloader_admissions: Arc::downgrade(&state.downloader_admissions),
            jellyfin_server_id: Arc::downgrade(&state.jellyfin_server_id),
            indexer: Arc::downgrade(&state.indexer),
            downloader: Arc::downgrade(&state.downloader),
            torrent_payload_fetcher: Arc::downgrade(&state.torrent_payload_fetcher),
            catalog: Arc::downgrade(&state.catalog),
            configuration_memory: Arc::downgrade(&state.configuration_memory),
            similar_reads: Arc::downgrade(&state.similar_reads),
            scan_catalog: Arc::downgrade(&state.scan_catalog),
            poster_fetch: Arc::downgrade(&state.poster_fetch),
            fanart_cache: Arc::downgrade(&state.fanart_cache),
            media_posters: Arc::downgrade(&state.media_posters),
            image_delivery: Arc::downgrade(&state.image_delivery),
            log_buffer: state.log_buffer.clone(),
            obscura: Arc::downgrade(&state.obscura),
            browser: Arc::downgrade(&state.browser),
            probe: Arc::downgrade(&state.probe),
            plugins: Arc::downgrade(&state.plugins),
            self_listen: state.self_listen,
            indexer_overlay_dir: state.indexer_overlay_dir.clone(),
            plugin_http_policy_override: state.plugin_http_policy_override.clone(),
            admin_trusted_plugins: state.admin_trusted_plugins.clone(),
            chapter_frames: Arc::downgrade(&state.chapter_frames),
            jellyfin_candidates: Arc::downgrade(&state.jellyfin_candidates),
            jellyfin_heavy_items: Arc::downgrade(&state.jellyfin_heavy_items),
            jellyfin_hydrated_rows: Arc::downgrade(&state.jellyfin_hydrated_rows),
            query_phase_totals: Arc::downgrade(&state.query_phase_totals),
            protocol_selection_barrier: state
                .protocol_selection_barrier
                .as_ref()
                .map(Arc::downgrade),
            library_header_barrier: state.library_header_barrier.as_ref().map(Arc::downgrade),
            library_read_stage_barrier: state
                .library_read_stage_barrier
                .as_ref()
                .map(Arc::downgrade),
            statistics_phase_barrier: state.statistics_phase_barrier.as_ref().map(Arc::downgrade),
            fingerprint_settings_after_write_barrier: state
                .fingerprint_settings_after_write_barrier
                .as_ref()
                .map(Arc::downgrade),
            fingerprint_cancel_after_write_barrier: state
                .fingerprint_cancel_after_write_barrier
                .as_ref()
                .map(Arc::downgrade),
            rollback_before_stage_barrier: state
                .rollback_before_stage_barrier
                .as_ref()
                .map(Arc::downgrade),
            admit_replay_before_pending_barrier: state
                .admit_replay_before_pending_barrier
                .as_ref()
                .map(Arc::downgrade),
        }
    }

    pub(crate) fn upgrade(&self) -> Option<ApiState> {
        Some(ApiState {
            store: self.store.upgrade()?,
            library_reads: self.library_reads.upgrade()?,
            writers: self.writers.upgrade()?,
            password_login: self.password_login.upgrade()?,
            http_work: self.http_work.upgrade()?,
            chapter_work: self.chapter_work.upgrade()?,
            discover_work: self.discover_work.upgrade()?,
            search_work: self.search_work.upgrade()?,
            season_enrichment_work: self.season_enrichment_work.upgrade()?,
            fs_work: self.fs_work.upgrade()?,
            artwork_reads: self.artwork_reads.upgrade()?,
            jobs_read_work: self.jobs_read_work.upgrade()?,
            browser_reconcile: self.browser_reconcile.upgrade()?,
            backdrop_enrichment: self.backdrop_enrichment.upgrade()?,
            notify_transport: self.notify_transport.upgrade()?,
            notifications: self.notifications.upgrade()?,
            subtitle_delivery: self.subtitle_delivery.upgrade()?,
            file_stats: self.file_stats.upgrade()?,
            library_files: self.library_files.upgrade()?,
            theintrodb_negative: self.theintrodb_negative.upgrade()?,
            theintrodb_factory: self.theintrodb_factory.upgrade()?,
            theintrodb_inflight: self.theintrodb_inflight.upgrade()?,
            chapter_probe: self.chapter_probe.upgrade()?,
            playback_clock: self.playback_clock.upgrade()?,
            scan_coordinator: self.scan_coordinator.upgrade()?,
            job_updates: self.job_updates.upgrade()?,
            cover_service: self.cover_service.upgrade()?,
            library_work: self.library_work.upgrade()?,
            strm_transitions: self.strm_transitions.upgrade()?,
            jobs: self.jobs.upgrade()?,
            jobs_readers: self.jobs_readers.upgrade()?,
            job_loop_control: self.job_loop_control.upgrade()?,
            instance_writable: self.instance_writable.upgrade()?,
            writable_startup_done: self.writable_startup_done.upgrade()?,
            runtime_workers_started: self.runtime_workers_started.upgrade()?,
            deferred_bootstrap: self.deferred_bootstrap.upgrade()?,
            write_gate: self.write_gate.upgrade()?,
            maintenance_executor: self.maintenance_executor.upgrade()?,
            maintenance_lock: self.maintenance_lock.upgrade()?,
            media_refs_retry_at: self.media_refs_retry_at.upgrade()?,
            subscribe_cleanup_cursor: self.subscribe_cleanup_cursor.upgrade()?,
            subscribe_jobs_cursor: self.subscribe_jobs_cursor.upgrade()?,
            subscribe_completion_sweep: self.subscribe_completion_sweep.upgrade()?,
            subscribe_coverage_sweep: self.subscribe_coverage_sweep.upgrade()?,
            active_job_attempts: self.active_job_attempts.upgrade()?,
            job_attempt_coordinator: self.job_attempt_coordinator.upgrade()?,
            subscribe_guards: self.subscribe_guards.upgrade()?,
            active_transfers: self.active_transfers.upgrade()?,
            subscribe_round_finished: self.subscribe_round_finished.upgrade()?,
            deleting_subscribes: self.deleting_subscribes.upgrade()?,
            manual_admit_inflight: self.manual_admit_inflight.upgrade()?,
            in_flight_download_ops: self.in_flight_download_ops.upgrade()?,
            downloader_admissions: self.downloader_admissions.upgrade()?,
            jellyfin_server_id: self.jellyfin_server_id.upgrade()?,
            indexer: self.indexer.upgrade()?,
            downloader: self.downloader.upgrade()?,
            torrent_payload_fetcher: self.torrent_payload_fetcher.upgrade()?,
            catalog: self.catalog.upgrade()?,
            configuration_memory: self.configuration_memory.upgrade()?,
            similar_reads: self.similar_reads.upgrade()?,
            scan_catalog: self.scan_catalog.upgrade()?,
            poster_fetch: self.poster_fetch.upgrade()?,
            fanart_cache: self.fanart_cache.upgrade()?,
            media_posters: self.media_posters.upgrade()?,
            image_delivery: self.image_delivery.upgrade()?,
            log_buffer: self.log_buffer.clone(),
            obscura: self.obscura.upgrade()?,
            browser: self.browser.upgrade()?,
            probe: self.probe.upgrade()?,
            plugins: self.plugins.upgrade()?,
            self_listen: self.self_listen,
            indexer_overlay_dir: self.indexer_overlay_dir.clone(),
            plugin_http_policy_override: self.plugin_http_policy_override.clone(),
            admin_trusted_plugins: self.admin_trusted_plugins.clone(),
            chapter_frames: self.chapter_frames.upgrade()?,
            jellyfin_candidates: self.jellyfin_candidates.upgrade()?,
            jellyfin_heavy_items: self.jellyfin_heavy_items.upgrade()?,
            jellyfin_hydrated_rows: self.jellyfin_hydrated_rows.upgrade()?,
            query_phase_totals: self.query_phase_totals.upgrade()?,
            protocol_selection_barrier: self
                .protocol_selection_barrier
                .as_ref()
                .and_then(Weak::upgrade),
            library_header_barrier: self.library_header_barrier.as_ref().and_then(Weak::upgrade),
            library_read_stage_barrier: self
                .library_read_stage_barrier
                .as_ref()
                .and_then(Weak::upgrade),
            statistics_phase_barrier: self
                .statistics_phase_barrier
                .as_ref()
                .and_then(Weak::upgrade),
            fingerprint_settings_after_write_barrier: self
                .fingerprint_settings_after_write_barrier
                .as_ref()
                .and_then(Weak::upgrade),
            fingerprint_cancel_after_write_barrier: self
                .fingerprint_cancel_after_write_barrier
                .as_ref()
                .and_then(Weak::upgrade),
            rollback_before_stage_barrier: self
                .rollback_before_stage_barrier
                .as_ref()
                .and_then(Weak::upgrade),
            admit_replay_before_pending_barrier: self
                .admit_replay_before_pending_barrier
                .as_ref()
                .and_then(Weak::upgrade),
        })
    }
}
