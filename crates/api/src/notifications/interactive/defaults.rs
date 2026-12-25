//! Default host-service adapters backing `InteractiveDeps`.

use std::str::FromStr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use domain::{
    Coverage, FetchMode, FilterId, LibraryId, Media, MediaKind, Subscribe, SubscribeId, Torrent,
    UserId, redact_notification_text,
};
use downloader::{
    DownloadOpContext, DownloadOutcome, DownloadSubmitter, FrozenDownloadPlan, SubmissionPurpose,
    TorrentSource,
};
use indexer::SiteFailure;
use store::ReaderPool;

use super::{
    CatalogCandidate, CatalogSearcher, CheckinSummary, CheckinTrigger, InteractiveDeps,
    InteractiveDownloader, JobSummary, JobsLister, StoreHandle, SubscribeCreator, TorrentCandidate,
    TorrentSearcher,
};
use crate::download_service::ApiDownloadService;
use crate::management::{ApiState, WeakApiState};
use crate::notifications::driver::BoxFuture;
use crate::notifications::pairing::PairingManager;
use crate::plugins::hooks_runtime;

const SEARCH_BUDGET: Duration = Duration::from_secs(15);
const INSTANCE_STOPPED_ERR: &str = "实例已停止";

enum JobsReaderRef {
    Strong(Arc<ReaderPool>),
    Weak(Weak<ReaderPool>),
}

impl Clone for JobsReaderRef {
    fn clone(&self) -> Self {
        match self {
            Self::Strong(p) => Self::Strong(p.clone()),
            Self::Weak(w) => Self::Weak(w.clone()),
        }
    }
}

pub struct ReaderPoolJobsLister {
    readers: Option<JobsReaderRef>,
}

impl ReaderPoolJobsLister {
    pub fn new(readers: Option<Arc<ReaderPool>>) -> Self {
        Self {
            readers: readers.map(JobsReaderRef::Strong),
        }
    }

    pub fn new_weak(readers: Weak<ReaderPool>) -> Self {
        Self {
            readers: Some(JobsReaderRef::Weak(readers)),
        }
    }
}

impl JobsLister for ReaderPoolJobsLister {
    fn list_recent<'a>(&'a self, limit: usize) -> BoxFuture<'a, Result<Vec<JobSummary>, String>> {
        let readers = self.readers.clone();
        Box::pin(async move {
            let readers = match readers {
                None => return Ok(Vec::new()),
                Some(JobsReaderRef::Strong(pool)) => pool,
                Some(JobsReaderRef::Weak(weak)) => weak
                    .upgrade()
                    .ok_or_else(|| INSTANCE_STOPPED_ERR.to_string())?,
            };
            let rows = crate::jobs_readers::read_async(readers, move |qr| qr.recent_jobs(limit))
                .await
                .map_err(|e| e.to_string())?;
            Ok(rows
                .into_iter()
                .map(|j| {
                    let summary = j
                        .error
                        .clone()
                        .or(j.progress.clone())
                        .unwrap_or_else(|| "正常".to_string());
                    JobSummary {
                        kind: j.kind.as_str().to_string(),
                        status: j.status.as_str().to_string(),
                        summary,
                    }
                })
                .collect())
        })
    }
}

pub struct HostCatalogSearcher {
    state: WeakApiState,
}

impl CatalogSearcher for HostCatalogSearcher {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<CatalogCandidate>, String>> {
        let weak_state = self.state.clone();
        let query = query.to_string();
        Box::pin(async move {
            let state = weak_state
                .upgrade()
                .ok_or_else(|| INSTANCE_STOPPED_ERR.to_string())?;
            state
                .search_work
                .run(SEARCH_BUDGET, move || {
                    let catalog = state.catalog.as_ref();
                    let movies = catalog.search_movie(&query).unwrap_or_default().into_iter();
                    let shows = catalog.search_tv(&query).unwrap_or_default().into_iter();
                    merge_catalog_hits(movies, shows, limit)
                })
                .await
                .map_err(|e| e.to_string())
        })
    }
}

fn merge_catalog_hits(
    mut movies: impl Iterator<Item = media::CatalogHit>,
    mut shows: impl Iterator<Item = media::CatalogHit>,
    limit: usize,
) -> Vec<CatalogCandidate> {
    let mut out = Vec::with_capacity(limit);
    while out.len() < limit {
        let mut progressed = false;
        if let Some(hit) = movies.next() {
            progressed = true;
            out.push(CatalogCandidate {
                media: hit.media,
                overview: None,
                poster_url: hit.poster_path,
            });
            if out.len() >= limit {
                break;
            }
        }
        if let Some(hit) = shows.next() {
            progressed = true;
            out.push(CatalogCandidate {
                media: hit.media,
                overview: None,
                poster_url: hit.poster_path,
            });
        }
        if !progressed {
            break;
        }
    }
    out
}

pub struct HostTorrentSearcher {
    state: WeakApiState,
}

fn budget_failure_outcome(
    site: &domain::Site,
    generation: u64,
    error: String,
) -> indexer::SearchOutcome {
    indexer::SearchOutcome {
        generation,
        torrents: Vec::new(),
        failures: vec![SiteFailure {
            site_id: site.id,
            provider_id: Some(site.profile_id.clone()),
            generation,
            kind: indexer::SiteFailureKind::Budget,
            error,
        }],
    }
}

async fn search_site_for_interactive(
    state: ApiState,
    snap: Arc<indexer::RegistrySnapshot>,
    site: domain::Site,
    kw: String,
    cats: Vec<String>,
) -> (String, Vec<Torrent>, Vec<SiteFailure>) {
    let outcome = match state.search_work.try_reserve() {
        Err(err) => {
            let msg = format!("search budget unavailable: {err}");
            tracing::warn!(
                site_id = %site.id,
                site = %site.name,
                error = %msg,
                "interactive torrent search skipped site due to budget"
            );
            budget_failure_outcome(&site, snap.generation(), msg)
        }
        Ok(res) => {
            let idx = state.indexer.clone();
            let s_req = site.clone();
            let kw_req = kw.clone();
            let cats_req = cats.clone();
            match res
                .run(SEARCH_BUDGET, move || {
                    idx.search_page_categories_with_snapshot(
                        &snap,
                        std::slice::from_ref(&s_req),
                        &kw_req,
                        1,
                        &cats_req,
                    )
                })
                .await
            {
                Ok(out) => out,
                Err(err) => budget_failure_outcome(&site, 0, format!("search failed: {err}")),
            }
        }
    };
    for failure in &outcome.failures {
        tracing::warn!(
            site_id = %site.id,
            site = %site.name,
            error = %redact_notification_text(&failure.error),
            "interactive torrent search site failure"
        );
    }
    let site_name = site.name.clone();
    let torrents = tokio::task::spawn_blocking(move || {
        hooks_runtime::run_search_site_after(&state, &site, &kw, 1, &cats, outcome.torrents).0
    })
    .await
    .unwrap_or_default();
    (site_name, torrents, outcome.failures)
}

fn rank_torrent_candidates(
    final_items: Vec<(Torrent, String)>,
    limit: usize,
) -> Vec<TorrentCandidate> {
    let mut candidates: Vec<TorrentCandidate> = final_items
        .into_iter()
        .map(|(torrent, site_name)| TorrentCandidate { site_name, torrent })
        .collect();
    candidates.sort_by(|a, b| {
        b.torrent
            .free
            .cmp(&a.torrent.free)
            .then_with(|| b.torrent.seeders.cmp(&a.torrent.seeders))
    });
    candidates.truncate(limit);
    candidates
}

async fn execute_interactive_search(
    state: ApiState,
    query: String,
    limit: usize,
) -> Result<Vec<TorrentCandidate>, String> {
    let sites = tokio::task::spawn_blocking({
        let store = state.store.clone();
        move || store.list_enabled_sites()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| {
        tracing::error!(error = %e, "failed to load enabled sites for interactive search");
        e.to_string()
    })?;
    if sites.is_empty() {
        return Ok(Vec::new());
    }

    let sb = tokio::task::spawn_blocking({
        let st = state.clone();
        let kw = query.clone();
        move || hooks_runtime::run_search_before(&st, sites, kw, 1, Vec::new())
    })
    .await
    .map_err(|e| e.to_string())?;
    if let Some(reason) = sb.rejected_reason {
        return Err(redact_notification_text(&reason));
    }

    let snapshot = state.indexer.snapshot();
    let mut tasks = tokio::task::JoinSet::new();
    for site in sb.sites {
        tasks.spawn(search_site_for_interactive(
            state.clone(),
            snapshot.clone(),
            site,
            sb.keyword.clone(),
            sb.categories.clone(),
        ));
    }

    let mut raw_items: Vec<(Torrent, String)> = Vec::new();
    let mut all_failures: Vec<SiteFailure> = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok((site_name, torrents, failures)) = joined {
            all_failures.extend(failures);
            for torrent in torrents {
                raw_items.push((torrent, site_name.clone()));
            }
        }
    }

    let final_items = tokio::task::spawn_blocking({
        let st = state.clone();
        move || {
            let (after_items, _) = hooks_runtime::run_search_after(&st, raw_items, &all_failures);
            let mut budget = hooks::RescoreBudget::new(&[]);
            hooks_runtime::run_filter_after(&st, after_items, &mut budget).0
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(rank_torrent_candidates(final_items, limit))
}

impl TorrentSearcher for HostTorrentSearcher {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<TorrentCandidate>, String>> {
        let weak_state = self.state.clone();
        let query = query.to_string();
        Box::pin(async move {
            let state = weak_state
                .upgrade()
                .ok_or_else(|| INSTANCE_STOPPED_ERR.to_string())?;
            execute_interactive_search(state, query, limit).await
        })
    }
}

pub struct HostSubscribeCreator {
    state: WeakApiState,
}

impl SubscribeCreator for HostSubscribeCreator {
    fn create_subscribe<'a>(
        &'a self,
        user_id: UserId,
        media: Media,
        coverage: Coverage,
    ) -> BoxFuture<'a, Result<Subscribe, String>> {
        let weak_state = self.state.clone();
        Box::pin(async move {
            let state = weak_state
                .upgrade()
                .ok_or_else(|| INSTANCE_STOPPED_ERR.to_string())?;
            if let Err(resp) = state
                .require_writable()
                .and_then(|_| state.require_write_admitted())
            {
                return Err(describe_checkin_rejection(resp).await);
            }
            let http_work = state.http_work.clone();
            let res = http_work
                .run_to_completion(move || {
                    crate::http::store_wait::with_foreground_store(&state, |_store| {
                        create_default_subscribe_sync(&state, user_id, media, coverage)
                    })
                })
                .await
                .map_err(|e| e.to_string())?;
            match res {
                Ok(inner) => inner,
                Err(resp) => Err(describe_checkin_rejection(resp).await),
            }
        })
    }
}

fn create_default_subscribe_sync(
    state: &ApiState,
    user_id: UserId,
    media: Media,
    coverage: Coverage,
) -> Result<Subscribe, String> {
    let store = state.store.as_ref();
    let media_kind = media.kind;
    let auto_lib = crate::http::routing_preview::auto_match_library(
        state,
        media_kind,
        media.tmdb_id.as_deref(),
        Some(user_id),
    );
    let library_id = auto_lib
        .as_ref()
        .and_then(|lib| LibraryId::from_str(&lib.id).ok())
        .or_else(|| {
            store
                .default_library(media_kind)
                .ok()
                .flatten()
                .and_then(|lib| LibraryId::from_str(&lib.id).ok())
        });
    let filter_id = resolve_default_filter_id(store, library_id, media_kind)?;
    let subscribe = Subscribe {
        id: SubscribeId::new(),
        user_id,
        media_id: media.id,
        coverage,
        fetch_mode: FetchMode::Search,
        filter_id,
        wash_cut: false,
        keep_old_versions: store
            .get_filter(filter_id)
            .ok()
            .flatten()
            .is_some_and(|f| f.keep_old_versions),
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        library_id,
        tracking_state: "active".to_string(),
        follow_future: false,
        search_interval_secs: crate::http::subscribe_schedule::default_interval(),
    };
    let (_, created) = crate::subscribe_create::create(state, media, subscribe, None, false)
        .map_err(|e| e.to_string())?;
    Ok(created)
}

fn resolve_default_filter_id(
    store: &crate::Store,
    library_id: Option<LibraryId>,
    media_kind: MediaKind,
) -> Result<FilterId, String> {
    let target_lib = match library_id {
        Some(id) => store.get_library(&id.to_string()).ok().flatten(),
        None => store.default_library(media_kind).ok().flatten(),
    };
    if let Some(lib) = target_lib
        && let Some(raw) = lib.default_filter_id.as_deref().filter(|s| !s.is_empty())
        && let Ok(id) = FilterId::from_str(raw)
        && store.get_filter(id).ok().flatten().is_some()
    {
        return Ok(id);
    }
    crate::management::default_filter_id(store)
        .map_err(|e| format!("{e:?}"))?
        .ok_or_else(|| "未配置默认过滤规则组".to_string())
}

pub struct HostInteractiveDownloader {
    state: WeakApiState,
}

impl InteractiveDownloader for HostInteractiveDownloader {
    fn submit_download<'a>(
        &'a self,
        _user_id: UserId,
        torrent: Torrent,
    ) -> BoxFuture<'a, Result<String, String>> {
        let weak_state = self.state.clone();
        Box::pin(async move {
            let state = weak_state
                .upgrade()
                .ok_or_else(|| INSTANCE_STOPPED_ERR.to_string())?;
            if let Err(resp) = state
                .require_writable()
                .and_then(|_| state.require_write_admitted())
            {
                return Err(describe_checkin_rejection(resp).await);
            }
            let service = ApiDownloadService::new(state);
            let source = TorrentSource::from_site_enclosure(&torrent.enclosure)
                .map_err(|e| e.to_string())?;
            let title = torrent.title.clone();
            let op_id = domain::PluginOperationId::new();
            let plan = FrozenDownloadPlan {
                torrent,
                source,
                purpose: SubmissionPurpose::Manual,
                downloader_id: None,
                frozen_endpoint: None,
                subscribe_id: None,
                subscribe_generation: None,
                policy_revision: None,
                media_id: None,
                score: None,
                release_override: None,
                force: false,
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                upload_limit: None,
                download_limit: None,
                sequential: false,
                first_last_piece: false,
                budget_key: None,
                plan_digest: None,
            };
            let op = DownloadOpContext {
                operation_id: op_id,
                cause_id: "notification-interactive".to_string(),
                subject: format!("user:{_user_id}"),
                idempotency_key: format!("interactive:{op_id}"),
                plugin_id: None,
                generation: None,
                config_revision: None,
                dry_run: false,
            };
            match service.submit(plan, op).await {
                Ok(DownloadOutcome::Submitted {
                    already_owned: true,
                    ..
                }) => Ok(format!("下载任务已存在：{title}")),
                Ok(DownloadOutcome::Submitted { .. }) => Ok(format!("已提交下载：{title}")),
                Ok(DownloadOutcome::Unknown { .. }) => {
                    Ok(format!("下载请求已发出，状态待确认：{title}"))
                }
                Ok(DownloadOutcome::Rejected { reason, .. }) => Err(reason),
                Ok(DownloadOutcome::Deferred { reason, .. }) => Ok(format!("下载已延后：{reason}")),
                Err(err) => Err(err.to_string()),
            }
        })
    }
}

pub struct HostCheckinTrigger {
    state: WeakApiState,
}

impl CheckinTrigger for HostCheckinTrigger {
    fn trigger_checkin<'a>(
        &'a self,
        _user_id: UserId,
    ) -> BoxFuture<'a, Result<CheckinSummary, String>> {
        let weak_state = self.state.clone();
        Box::pin(async move {
            let state = weak_state
                .upgrade()
                .ok_or_else(|| INSTANCE_STOPPED_ERR.to_string())?;
            let sites = tokio::task::spawn_blocking({
                let store = state.store.clone();
                move || store.list_enabled_sites()
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            let total_sites = sites.len();
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            let mut details = Vec::new();

            for site in sites {
                let site_name = site.name.clone();
                let site_id = site.id;
                let observed = match tokio::task::spawn_blocking({
                    let store = state.store.clone();
                    move || store.observe_site(site_id)
                })
                .await
                {
                    Ok(Ok(Some(obs))) => obs,
                    Ok(Ok(None)) => continue,
                    Ok(Err(err)) => {
                        failed += 1;
                        let msg = redact_notification_text(&err.to_string());
                        tracing::warn!(site_id = %site_id, site = %site_name, error = %msg, "failed to observe site for checkin");
                        details.push(format!("• {site_name}：读取站点状态失败（{msg}）"));
                        continue;
                    }
                    Err(err) => {
                        failed += 1;
                        details.push(format!("• {site_name}：内部错误（{err}）"));
                        continue;
                    }
                };
                let http_work = state.http_work.clone();
                let st = state.clone();
                let outcome = http_work
                    .run_to_completion(move || {
                        crate::site_maintenance::perform_foreground_check_in(&st, &observed)
                    })
                    .await;
                match outcome {
                    Ok(Ok(Ok(res))) => {
                        succeeded += 1;
                        let note = if res.deduplicated {
                            "今日已签到"
                        } else {
                            "签到成功"
                        };
                        details.push(format!("• {site_name}：{note}"));
                    }
                    Ok(Ok(Err(err))) => {
                        failed += 1;
                        let msg = redact_notification_text(&err.to_string());
                        tracing::warn!(site_id = %site_id, site = %site_name, error = %msg, "interactive site checkin failed");
                        details.push(format!("• {site_name}：失败（{msg}）"));
                    }
                    Ok(Err(response)) => {
                        failed += 1;
                        let reason = describe_checkin_rejection(response).await;
                        tracing::warn!(site_id = %site_id, site = %site_name, error = %reason, "interactive site checkin rejected");
                        details.push(format!("• {site_name}：失败（{reason}）"));
                    }
                    Err(err) => {
                        failed += 1;
                        let msg = redact_notification_text(&err.to_string());
                        tracing::warn!(site_id = %site_id, site = %site_name, error = %msg, "interactive site checkin budget error");
                        details.push(format!("• {site_name}：失败（{msg}）"));
                    }
                }
            }
            Ok(CheckinSummary {
                total_sites,
                succeeded,
                failed,
                detail: details.join("\n"),
            })
        })
    }
}

async fn describe_checkin_rejection(response: axum::response::Response) -> String {
    let status = response.status();
    let body_bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap_or_default();
    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body_bytes)
        && let Some(err_obj) = json.get("error")
    {
        let code = err_obj.get("code").and_then(serde_json::Value::as_str);
        let message = err_obj.get("message").and_then(serde_json::Value::as_str);
        if let (Some(c), Some(m)) = (code, message) {
            return redact_notification_text(&format!("{c}: {m}"));
        }
        if let Some(m) = message {
            return redact_notification_text(m);
        }
    }
    match status {
        axum::http::StatusCode::CONFLICT => "实例当前只读或存在冲突 (HTTP 409)".to_string(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE => {
            "服务繁忙，请稍后重试 (HTTP 503)".to_string()
        }
        axum::http::StatusCode::GATEWAY_TIMEOUT => "签到超时 (HTTP 504)".to_string(),
        other => format!("HTTP {other}"),
    }
}

pub fn default_interactive_deps(state: ApiState, pairing: Arc<PairingManager>) -> InteractiveDeps {
    let weak_state = WeakApiState::from_state(&state);
    InteractiveDeps {
        store: StoreHandle::Weak(Arc::downgrade(&state.store)),
        pairing,
        instance_writable: Some(state.instance_writable.clone()),
        write_gate: Some(state.write_gate.clone()),
        jobs_lister: Arc::new(ReaderPoolJobsLister::new_weak(Arc::downgrade(
            &state.jobs_readers,
        ))),
        catalog_search: Arc::new(HostCatalogSearcher {
            state: weak_state.clone(),
        }),
        torrent_search: Arc::new(HostTorrentSearcher {
            state: weak_state.clone(),
        }),
        subscribe_creator: Arc::new(HostSubscribeCreator {
            state: weak_state.clone(),
        }),
        download_submitter: Arc::new(HostInteractiveDownloader {
            state: weak_state.clone(),
        }),
        checkin_trigger: Arc::new(HostCheckinTrigger { state: weak_state }),
    }
}
