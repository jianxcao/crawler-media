use domain::{FetchMode, SubscribeId};
use jobs::{Job, JobKind, Runner};

use crate::management::ApiState;

pub(crate) mod finish_search;
use finish_search::finish_search;
mod search;
pub use search::{page_is_full_and_irrelevant, search_keywords_for};
pub(crate) use search::{
    report_site_failures, search_torrents_for_subscribe,
    search_torrents_for_subscribe_with_snapshot,
};
pub(crate) mod transfer;
pub use transfer::transfer_one;

pub(crate) type RssBatch = (Vec<domain::Torrent>, bool, Vec<String>);

pub(crate) fn notify(state: &ApiState, title: &str, content: &str) {
    // Extract config synchronously (parking_lot guard must not cross await),
    // then send best-effort on the current runtime.
    let (url, token): (Option<String>, Option<String>) = {
        let store = state.store.as_ref();
        (
            crate::http::notify::notify_url(&store),
            crate::http::notify::notify_token(&store),
        )
    };
    if url.as_deref().unwrap_or_default().is_empty()
        || token.as_deref().unwrap_or_default().is_empty()
    {
        return; // not configured
    }
    let title = title.to_string();
    let content = content.to_string();
    let url = url.clone().unwrap_or_default();
    let token = token.clone().unwrap_or_default();
    // Send on a detached thread so it never blocks the job loop nor the
    // tokio runtime shutdown in tests.
    std::thread::spawn(move || {
        let _ = crate::http::notify::send_configured(&url, &token, &title, &content);
    });
}

fn rss_torrents_for_sites(state: &ApiState, sites: &[domain::Site]) -> RssBatch {
    let snapshot = state.indexer.snapshot();
    rss_torrents_for_sites_with_snapshot(state, &snapshot, sites)
}

pub(crate) fn rss_torrents_for_sites_with_snapshot(
    state: &ApiState,
    snapshot: &indexer::RegistrySnapshot,
    sites: &[domain::Site],
) -> RssBatch {
    let sb = crate::plugins::hooks_runtime::run_search_before(
        state,
        sites.to_vec(),
        String::new(),
        1,
        Vec::new(),
    );
    if sb.rejected_reason.is_some() || sb.sites.is_empty() {
        tracing::info!(
            rejected_reason = ?sb.rejected_reason,
            "search.before 过滤跳过订阅 RSS 抓取"
        );
        return (Vec::new(), true, Vec::new());
    }
    let outcome = state.indexer.rss_with_snapshot(snapshot, &sb.sites);
    let mut failures = Vec::new();
    let succeeded = report_site_failures(&outcome, &sb.sites, "rss", &mut failures);
    let torrents = search::apply_subscribe_search_hooks(
        state,
        &sb.sites,
        &sb.keyword,
        1,
        &sb.categories,
        outcome,
    );
    (torrents, succeeded, failures)
}

pub struct StateRunner {
    pub state: ApiState,
}

impl Runner for StateRunner {
    fn run(&self, job: &Job) -> Result<(), String> {
        match job.kind {
            JobKind::SubscribeSearch => {
                let jobs::JobScope::Subscribe(id) = job.scope else {
                    return Err("SubscribeSearch requires Subscribe scope".into());
                };
                search(&self.state, job, id, None)
            }
            JobKind::SubscribeRss => run_rss_for_subscriptions(&self.state, job),
            JobKind::Transfer => transfer(&self.state),
            JobKind::WatchIntake => crate::watch_intake::run(&self.state),
            JobKind::Scrape => crate::watch_scrape::run(&self.state),
            JobKind::CatalogRefresh => crate::catalog_refresh::run(&self.state, &job.payload),
            JobKind::DiscoverRefresh => crate::discover_refresh::run(&self.state),
            // 维护任务：策略解析、固定 cutoff、批间取消检查与报告都在
            // `maintenance::run` 里。它只在**不持 Queue 锁**的正式 job_loop 路径执行。
            JobKind::DatabaseMaintenance
            | JobKind::JobsRetention
            | JobKind::PlaybackHistoryRetention
            | JobKind::DataRetention => crate::maintenance::run(&self.state, job),
            JobKind::BrowserReconcile => {
                crate::http::browser_settings::reconcile_obscura(&self.state);
                Ok(())
            }
            JobKind::PluginTask => crate::plugins::run_task_job(&self.state, job),
            JobKind::PluginCommand => crate::plugins::run_command_job(&self.state, job),
            JobKind::PluginReconcile => crate::plugins::run_reconcile_job(&self.state, job),
        }
    }
}

fn search(
    state: &ApiState,
    job: &Job,
    subscribe_id: SubscribeId,
    rss_batch: Option<&RssBatch>,
) -> Result<(), String> {
    let (subscribe, media, _filter, sites) = {
        let store = state.store.as_ref();
        let maybe_sub = store
            .get_subscribe(subscribe_id)
            .map_err(|e| e.to_string())?;
        let Some(subscribe) = maybe_sub else {
            // Stop scheduling an orphan Search while preserving its active outcome.
            // Explicit/durable Subscribe deletion owns identity/history cleanup.
            if let (JobKind::SubscribeSearch, jobs::JobScope::Subscribe(id), Some(_)) =
                (job.kind, job.scope, job.def_id)
            {
                let jobs = state
                    .jobs
                    .acquire()
                    .map_err(|error| format!("orphan Subscribe Job cleanup admission: {error}"))?;
                jobs.set_def_enabled(jobs::JobIdentity::subscribe_search(id), false)
                    .map_err(|error| format!("orphan Subscribe Job cleanup: {error}"))?;
            }
            return Ok(());
        };
        let media = store
            .get_media(subscribe.media_id)
            .map_err(|e| e.to_string())?
            .ok_or("Media not found")?;
        let filter = store
            .get_filter(subscribe.filter_id)
            .map_err(|e| e.to_string())?
            .ok_or("Filter not found")?;
        let sites = store.list_enabled_sites().map_err(|e| e.to_string())?;
        (subscribe, media, filter, sites)
    };
    if subscribe.tracking_state == "paused" {
        return Ok(());
    }
    let mut subscribe = subscribe;
    if crate::completion::skip_search(state, &mut subscribe) {
        return Ok(());
    }
    if job.kind == JobKind::SubscribeSearch
        && subscribe.fetch_mode != FetchMode::Rss
        && crate::air_gate::all_wanted_unaired(state, &subscribe, &media)
    {
        // Even when air-date gate skips site search, check whether an ended show's
        // open-window subscription is already complete so it converges to `completed`
        // (and disables its scheduled search job or auto-deletes if enabled).
        notify_subscription_complete(state, &subscribe, &media, false)?;
        return Ok(());
    }
    let (mut torrents, search_keywords, succeeded, failures) =
        match (job.kind, subscribe.fetch_mode) {
            (JobKind::SubscribeRss, _) | (_, FetchMode::Rss) => {
                let (torrents, succeeded, failures) = rss_batch
                    .cloned()
                    .unwrap_or_else(|| rss_torrents_for_sites(state, &sites));
                (torrents, Vec::new(), succeeded, failures)
            }
            // FetchMode::Both = RSS + 关键词搜索都要：按 enclosure 去重合并，
            // 不能只走关键词搜索（旧行为让「两者」实际只有搜索）。
            (_, FetchMode::Both) => {
                let snapshot = state.indexer.snapshot();
                let (mut merged, keywords, search_succeeded, mut failures) =
                    search_torrents_for_subscribe_with_snapshot(
                        state,
                        &snapshot,
                        &sites,
                        &media,
                        &subscribe.coverage,
                    );
                let mut seen: std::collections::HashSet<String> =
                    merged.iter().map(|t| t.enclosure.clone()).collect();
                let (rss_torrents, rss_succeeded, rss_failures) =
                    rss_torrents_for_sites_with_snapshot(state, &snapshot, &sites);
                failures.extend(rss_failures);
                for torrent in rss_torrents {
                    if seen.insert(torrent.enclosure.clone()) {
                        merged.push(torrent);
                    }
                }
                (
                    merged,
                    keywords,
                    search_succeeded || rss_succeeded,
                    failures,
                )
            }
            _ => {
                let (torrents, keywords, succeeded, failures) =
                    search_torrents_for_subscribe(state, &sites, &media, &subscribe.coverage);
                (torrents, keywords, succeeded, failures)
            }
        };
    if !succeeded {
        return Err(format!("所有索引站点均搜索失败: {}", failures.join("; ")));
    }
    // 换源（replace）Job 会带上要排除的 enclosure：把卡住的那个候选剔除，
    // 让本轮只可能选出**别的**源。普通定时搜索不带该字段，行为不变。
    if let Some(excluded) = payload_exclude_enclosure(&job.payload) {
        let before = torrents.len();
        torrents.retain(|torrent| torrent.enclosure != excluded);
        tracing::info!(
            subscribe_id = %subscribe_id,
            excluded = %excluded,
            dropped = before - torrents.len(),
            "换源搜索已排除卡住的种子"
        );
    }
    let torrents = crate::season_check::drop_misnumbered(state, &subscribe, &media, torrents);
    finish_search(state, &subscribe, torrents, search_keywords)
}

fn run_rss_for_subscriptions(state: &ApiState, job: &Job) -> Result<(), String> {
    let (subscriptions, sites) = {
        let store = state.store.as_ref();
        (
            store
                .list_all_subscribes()
                .map_err(|error| error.to_string())?,
            store
                .list_enabled_sites()
                .map_err(|error| error.to_string())?,
        )
    };
    let subscriptions: Vec<_> = subscriptions
        .into_iter()
        .filter(|subscribe| {
            subscribe.tracking_state == "active"
                && matches!(subscribe.fetch_mode, FetchMode::Rss | FetchMode::Both)
        })
        .collect();
    if subscriptions.is_empty() {
        return Ok(());
    }
    let batch = rss_torrents_for_sites(state, &sites);
    if !batch.1 {
        return Err(format!("所有索引站点均搜索失败: {}", batch.2.join("; ")));
    }
    let mut ran = 0usize;
    let mut failed = 0usize;
    for subscribe in subscriptions {
        if let Err(error) = search(state, job, subscribe.id, Some(&batch)) {
            tracing::error!(subscribe_id = %subscribe.id, %error, "RSS 订阅搜索失败，继续处理其他订阅");
            failed += 1;
        }
        ran += 1;
    }
    tracing::info!(subscriptions = ran, "RSS 订阅轮询完成");
    if ran > 0 && failed == ran {
        return Err(format!("所有 RSS 订阅搜索均失败（{failed} 个订阅）"));
    }
    Ok(())
}

/// Optional `exclude_enclosure` in a search Job payload (replacement searches).
fn payload_exclude_enclosure(payload: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()?
        .get("exclude_enclosure")?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 覆盖范围全部入库 → 幂等发一次「订阅已完成」通知（setting 标记）。
pub(crate) fn notify_subscription_complete(
    state: &ApiState,
    subscribe: &domain::Subscribe,
    media: &domain::Media,
    caller_holds_active_transfer: bool,
) -> Result<(), String> {
    let Some(subscribe) = crate::completion::mark_if_complete(state, subscribe) else {
        return Ok(());
    };
    // L4: observe disk without holding the Subscribe decision guard.
    let done = crate::completion::units_on_disk(state, &subscribe);
    let mut should_notify = false;
    {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        if !crate::completion::current_is_unchanged(state, &subscribe)
            .map_err(|error| error.to_string())?
        {
            return Ok(());
        }
        let store = state.store.as_ref();
        let key = format!("subscribe.completed:{}", subscribe.id);
        if !done {
            store
                .delete_setting(&key)
                .map_err(|error| error.to_string())?;
            return Ok(());
        }
        if store
            .get_setting(&key)
            .map_err(|error| error.to_string())?
            .is_none()
        {
            store
                .put_setting(&key, "1")
                .map_err(|error| error.to_string())?;
            should_notify = true;
        }
    }
    if should_notify {
        notify(
            state,
            "订阅已完成",
            &format!("「{}」已全部入库，订阅目标达成", media.title),
        );
    }
    if subscribe.tracking_state == crate::completion::COMPLETED {
        crate::completion::auto_delete_completed_if_enabled(
            state,
            &subscribe,
            caller_holds_active_transfer,
        );
    }
    Ok(())
}

/// 一轮搜索后物化工单历史：仍在追踪的单元累加 search_attempts，
/// 被规则组拒绝的候选记拒绝原因。grabbed 由下载操作确认时在同一事务中记录。
fn record_wanted_round<D: downloader::Downloader + ?Sized>(
    state: &ApiState,
    subscribe: &domain::Subscribe,
    added: &subscribe::Added<'_, D>,
    cap: Option<u32>,
    catalog_max: Option<u32>,
) -> Result<(), String> {
    let now = crate::job_loop::unix_now();
    let store = state.store.as_ref();
    let facts = store
        .load_subscribe_facts(subscribe.id)
        .map_err(|e| e.to_string())?;
    let pending = store
        .load_pending(subscribe.id)
        .map_err(|e| e.to_string())?;
    let history = store
        .load_wanted_history(subscribe.id)
        .map_err(|e| e.to_string())?;
    // 仍在追踪 = coverage 内且未入库的单元。
    let observed = added
        .rejected
        .iter()
        .filter(|candidate| {
            subscribe::candidate_matches_subscribe(subscribe, added.input.media, &candidate.release)
        })
        .filter_map(|candidate| candidate.release.episode_to.or(candidate.release.episode));
    let tracked: Vec<(Option<u32>, Option<u32>)> = crate::air_gate::cap_units(
        crate::open_coverage::units_bounded(
            subscribe,
            added.input.media,
            &facts,
            &pending,
            &history,
            observed,
            Some(catalog_max.unwrap_or(0)),
        ),
        cap,
    )
    .into_iter()
    .filter(|(season, episode)| facts.get(*season, *episode).is_none())
    .collect();
    if !tracked.is_empty() {
        store
            .touch_wanted_searches(subscribe.id, &tracked, now)
            .map_err(|e| e.to_string())?;
    }
    let site_names: std::collections::HashMap<domain::SiteId, String> = store
        .list_enabled_sites()
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();

    for scored in &added.rejected {
        let site_name = site_names
            .get(&scored.torrent.site_id)
            .map(|s| s.as_str())
            .unwrap_or("未知站点");
        let reason = format!("{} · {}：未匹配规则组", site_name, scored.torrent.title);
        for (season, episode) in covered_units(&scored.release) {
            if tracked.contains(&(season, episode)) {
                store
                    .record_wanted_reject(subscribe.id, season, episode, &reason, now)
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

/// 一个 Release 覆盖到的单元（season 未知时按 movie 单元记）。
pub(crate) fn covered_units(release: &domain::Release) -> Vec<(Option<u32>, Option<u32>)> {
    if release.season.is_none() {
        return vec![(None, None)];
    }
    let units = release.covered_episodes();
    if units.is_empty() {
        return vec![(release.season, None)];
    }
    units
        .into_iter()
        .map(|(season, episode)| (Some(season), Some(episode)))
        .collect()
}

fn transfer(state: &ApiState) -> Result<(), String> {
    let subscribes = state
        .store
        .as_ref()
        .list_all_subscribes()
        .map_err(|e| e.to_string())?;
    let mut failures = 0usize;
    for subscribe in subscribes {
        if let Err(error) = transfer_one(state, subscribe.id) {
            tracing::error!(subscribe_id = %subscribe.id, media_id = %subscribe.media_id,
                %error, "Subscribe Transfer 失败，继续处理其他订阅");
            failures += 1;
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(format!("{failures} Subscribe Transfer failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::{payload_exclude_enclosure, report_site_failures};

    #[test]
    fn plain_search_payload_has_no_exclusion() {
        assert_eq!(payload_exclude_enclosure(r#"{"subscribe_id":"s-1"}"#), None);
    }

    #[test]
    fn replacement_payload_carries_the_excluded_enclosure() {
        assert_eq!(
            payload_exclude_enclosure(
                r#"{"subscribe_id":"s-1","exclude_enclosure":"https://pt.example/dl?id=1"}"#
            ),
            Some("https://pt.example/dl?id=1".to_string())
        );
    }

    #[test]
    fn huge_release_wanted_units_are_capped() {
        let release = domain::Release {
            title: "Show".into(),
            year: None,
            season: Some(1),
            episode: Some(1),
            episode_to: Some(u32::MAX),
            resolution: None,
            source: None,
            codec: None,
            hdr: None,
            subtitle_language: None,
            audio_language: None,
            group: None,
            confidence: domain::Confidence::High,
            season_inferred: false,
        };
        let units = super::covered_units(&release);
        assert_eq!(units.len(), domain::Coverage::MAX_EPISODES as usize);
        assert_eq!(units[0], (Some(1), Some(1)));
        assert_eq!(
            units[units.len() - 1],
            (Some(1), Some(domain::Coverage::MAX_EPISODES))
        );
    }

    #[test]
    fn empty_or_malformed_exclusion_is_ignored() {
        assert_eq!(
            payload_exclude_enclosure(r#"{"subscribe_id":"s-1","exclude_enclosure":""}"#),
            None
        );
        assert_eq!(payload_exclude_enclosure("not json"), None);
        assert_eq!(payload_exclude_enclosure(r#"{"subscribe_id":"s-1"}"#), None);
    }

    fn site() -> domain::Site {
        domain::Site {
            id: domain::SiteId::new(),
            name: "site".into(),
            url: "https://example.invalid".into(),
            profile_id: "fixture".into(),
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
    fn all_site_failures_mark_a_search_round_failed_but_partial_failure_does_not() {
        let sites = [site(), site()];
        let outcome = indexer::SearchOutcome {
            generation: 1,
            torrents: Vec::new(),
            failures: sites
                .iter()
                .map(|site| indexer::SiteFailure {
                    site_id: site.id,
                    provider_id: Some(site.profile_id.clone()),
                    generation: 1,
                    kind: indexer::SiteFailureKind::Fetch,
                    error: "offline".into(),
                })
                .collect(),
        };
        let mut failures = Vec::new();
        assert!(!report_site_failures(
            &outcome,
            &sites,
            "search",
            &mut failures
        ));
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0], "site: offline");

        let partial = indexer::SearchOutcome {
            generation: 1,
            torrents: Vec::new(),
            failures: vec![indexer::SiteFailure {
                site_id: sites[0].id,
                provider_id: Some(sites[0].profile_id.clone()),
                generation: 1,
                kind: indexer::SiteFailureKind::Fetch,
                error: "offline".into(),
            }],
        };
        assert!(report_site_failures(
            &partial,
            &sites,
            "search",
            &mut Vec::new()
        ));
    }
}
