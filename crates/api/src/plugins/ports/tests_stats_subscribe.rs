use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use domain::{
    Coverage, FetchMode, FilterId, MaintenanceVia, Media, MediaId, MediaKind, Site, SiteId,
    Subscribe, SubscribeId, User, UserId, UserRole,
};
use indexer::{FetchRequest, Fetcher, IndexerError};
use parking_lot::Mutex;
use plugin_api::{ErrorCode, GuestRole, PageRequest};
use plugin_host::{HostPorts, Invocation};
use store::plugins::{
    PluginCommandCause, PluginGrant, PluginGrantScope, PluginLifecycleObservation, PluginSubject,
    PluginVersionMetadata,
};

use super::{ActiveAuth, ActiveInvocation, HostDeps, StoreHostPorts};
use crate::catalog::Catalog;
use crate::plugins::PluginInvocationRole;
use media::CatalogHit;

struct StatsMapFetcher {
    calls: Mutex<usize>,
    body: Mutex<String>,
}

impl Fetcher for StatsMapFetcher {
    fn fetch(&self, _req: &FetchRequest) -> Result<String, IndexerError> {
        *self.calls.lock() += 1;
        Ok(self.body.lock().clone())
    }
}

struct FakeCatalog {
    episodes: HashMap<(String, u32), Vec<media::EpisodeMeta>>,
    episode_errors: HashMap<(String, u32), String>,
    cached_episodes: HashMap<(String, u32), Vec<media::SeasonEpisode>>,
    movie_releases: HashMap<String, Option<String>>,
}

impl Catalog for FakeCatalog {
    fn search_movie(&self, _query: &str) -> Result<Vec<CatalogHit>, String> {
        Ok(vec![])
    }
    fn search_tv(&self, _query: &str) -> Result<Vec<CatalogHit>, String> {
        Ok(vec![])
    }
    fn popular_movie(&self) -> Result<Vec<CatalogHit>, String> {
        Ok(vec![])
    }
    fn popular_tv(&self) -> Result<Vec<CatalogHit>, String> {
        Ok(vec![])
    }
    fn now_playing_movie(&self) -> Result<Vec<CatalogHit>, String> {
        Ok(vec![])
    }
    fn on_the_air_tv(&self) -> Result<Vec<CatalogHit>, String> {
        Ok(vec![])
    }
    fn details(&self, _kind: MediaKind, _tmdb_id: &str) -> Result<Option<Media>, String> {
        Ok(None)
    }
    fn metadata(&self, kind: MediaKind, tmdb_id: &str) -> Result<Option<media::ItemMeta>, String> {
        if kind != MediaKind::Movie {
            return Ok(None);
        }
        Ok(self
            .movie_releases
            .get(tmdb_id)
            .cloned()
            .flatten()
            .map(|release_date| media::ItemMeta {
                release_date: Some(release_date),
                ..Default::default()
            }))
    }
    fn season_details(
        &self,
        tmdb_id: &str,
        season: u32,
    ) -> Result<Vec<media::EpisodeMeta>, String> {
        let key = (tmdb_id.to_string(), season);
        if let Some(err) = self.episode_errors.get(&key) {
            return Err(err.clone());
        }
        Ok(self.episodes.get(&key).cloned().unwrap_or_default())
    }
    fn cached_season_episodes(
        &self,
        tmdb_id: &str,
        season: u32,
    ) -> Result<Option<Vec<media::SeasonEpisode>>, String> {
        Ok(self
            .cached_episodes
            .get(&(tmdb_id.to_string(), season))
            .cloned())
    }
}

fn enable_plugin(
    store: &store::Store,
    pid: &str,
    grants: &[PluginGrant],
) -> store::plugins::PluginRecord {
    let p = store
        .register_plugin_version(
            &PluginVersionMetadata {
                plugin_id: pid.into(),
                package_hash: format!("{pid}:h1"),
                version: "1.0.0".into(),
                manifest_json: "{}".into(),
                config_schema_json: "{}".into(),
                state_schema: "1".into(),
                artifact_path: format!("plugins/{pid}/v1/task.wasm"),
                package_source: "development".into(),
                ui_metadata_ref: None,
                credential_bound: false,
            },
            0,
        )
        .unwrap();
    let p = store
        .replace_plugin_grants(&p.plugin_id, &p.package_hash, p.revision, grants)
        .unwrap();
    let op = store
        .begin_plugin_lifecycle(&p.plugin_id, p.revision, uuid::Uuid::new_v4(), true)
        .unwrap();
    store
        .finalize_plugin_lifecycle(&PluginLifecycleObservation {
            plugin_id: op.plugin_id,
            operation_id: op.active_operation_id.unwrap(),
            revision: op.revision,
            generation: op.generation,
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: true,
        })
        .unwrap()
}

fn register_task_inv(
    ports: &StoreHostPorts,
    state: &crate::management::ApiState,
    plugin: &store::plugins::PluginRecord,
    grants: Vec<PluginGrant>,
    subject: PluginSubject,
) -> (Invocation, super::InvocationGuard) {
    let authority = state
        .store
        .issue_plugin_state_authority(plugin, None)
        .unwrap();
    let mut inv = Invocation::new(&plugin.plugin_id, Duration::from_secs(5));
    inv.role = GuestRole::Task;
    inv.generation = u64::try_from(plugin.generation).unwrap();
    let guard = ports.register(
        inv.id().to_string(),
        ActiveInvocation {
            deps: HostDeps::from_state(state),
            auth: ActiveAuth::Runtime {
                authority,
                grants,
                invocation_site: None,
            },
            subject,
            cause: PluginCommandCause::root("test-stats-sub"),
            role: PluginInvocationRole::Task,
            manifest_http: Arc::new(Vec::new()),
            max_response_bytes: None,
            max_io_ms: None,
            delivered_event_id: None,
        },
    );
    (inv, guard)
}

#[test]
fn site_stats_detail_caches_until_refresh_and_enforces_scope() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(store::Store::open(dir.path().join("data")).unwrap());
    let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
    let fetcher = Arc::new(StatsMapFetcher {
        calls: Mutex::new(0),
        body: Mutex::new(
            r#"<html><body><a href="logout.php">out</a>
            <div id="info_block">
              <a href="userdetails.php?id=1" class="PowerUser_Name">alice</a>
              分享率: 2.5 上传量: 5.00 TiB 下载量: 2.00 TiB 魔力值: 100.5 当前做种: 12 做种体积: 1.50 TiB
            </div></body></html>"#
                .into(),
        ),
    });
    let state = crate::ApiState::new_arc(
        store.clone(),
        "tok".into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        fetcher.clone(),
        dl,
    )
    .unwrap();

    let s1 = Site {
        id: SiteId::new(),
        name: "S1".into(),
        url: "https://s1.example".into(),
        profile_id: "audiences".into(),
        cookie: Some("uid=1".into()),
        api_key: None,
        rss_url: None,
        proxy: None,
        rate_limit_per_minute: None,
        cdp_url: None,
        downloader_id: None,
        enabled: true,
        maintenance_via: MaintenanceVia::Http,
        browser_search: false,
        timezone: "UTC".into(),
    };
    let s2 = Site {
        id: SiteId::new(),
        name: "S2".into(),
        ..s1.clone()
    };
    store.insert_site(&s1).unwrap();
    store.insert_site(&s2).unwrap();

    let grants = vec![PluginGrant {
        capability: "read:sites".into(),
        scope: PluginGrantScope::Site(s1.id),
        sensitive: false,
    }];
    let plugin = enable_plugin(&store, "cm.site-statistic", &grants);
    let ports = StoreHostPorts::default();
    let (inv, _g) = register_task_inv(
        &ports,
        &state,
        &plugin,
        grants,
        PluginSubject::Task {
            plugin_id: "cm.site-statistic".into(),
            task_id: "collect".into(),
        },
    );

    let first = ports
        .site_stats_detail(&inv, &s1.id.to_string(), false)
        .unwrap();
    assert_eq!(first.uploaded, Some(5 * 1024_u64.pow(4)));
    assert_eq!(first.downloaded, Some(2 * 1024_u64.pow(4)));
    assert_eq!(first.ratio, Some(2.5));
    assert_eq!(first.bonus, Some(100.5));
    assert_eq!(first.seeding, Some(12));
    assert_eq!(first.username.as_deref(), Some("alice"));
    assert_eq!(*fetcher.calls.lock(), 1);

    // Cached read avoids re-fetching.
    let cached = ports
        .site_stats_detail(&inv, &s1.id.to_string(), false)
        .unwrap();
    assert_eq!(cached, first);
    assert_eq!(*fetcher.calls.lock(), 1);

    // refresh = true bypasses cache and picks up new stats.
    *fetcher.body.lock() = r#"<html><body><a href="logout.php">out</a>
        <div id="info_block">上传量: 6.00 TiB 下载量: 2.00 TiB</div></body></html>"#
        .into();
    let refreshed = ports
        .site_stats_detail(&inv, &s1.id.to_string(), true)
        .unwrap();
    assert_eq!(refreshed.uploaded, Some(6 * 1024_u64.pow(4)));
    assert_eq!(*fetcher.calls.lock(), 2);

    // Unscoped site is denied.
    let err = ports
        .site_stats_detail(&inv, &s2.id.to_string(), false)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);
}

#[test]
fn subscribe_and_catalog_ports_enrich_details_and_enforce_grants() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(store::Store::open(dir.path().join("data")).unwrap());
    let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
    let mut episodes = HashMap::new();
    episodes.insert(
        ("1396".into(), 1),
        vec![media::EpisodeMeta {
            episode_number: 5,
            name: Some("Gray Matter".into()),
            air_date: Some("2026-12-25".into()),
            ..Default::default()
        }],
    );
    let mut movie_releases = HashMap::new();
    movie_releases.insert("603".into(), Some("2026-12-25".into()));
    let state = crate::ApiState::new_arc(
        store.clone(),
        "tok".into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(StatsMapFetcher {
            calls: Mutex::new(0),
            body: Mutex::new(String::new()),
        }),
        dl,
    )
    .unwrap();
    let state = state.with_catalog(Arc::new(FakeCatalog {
        episodes,
        episode_errors: HashMap::new(),
        cached_episodes: HashMap::new(),
        movie_releases,
    }));

    let owner = User {
        id: UserId::new(),
        login: "alice".into(),
        enabled: true,
        role: UserRole::Member,
    };
    store.insert_user(&owner).unwrap();
    let filter_id = FilterId::new();
    store
        .insert_filter(&domain::Filter {
            id: filter_id,
            name: "default".into(),
            atoms: vec![],
            keep_old_versions: false,
        })
        .unwrap();

    let tv = Media {
        id: MediaId::new(),
        kind: MediaKind::Tv,
        title: "Breaking Bad".into(),
        original_title: None,
        year: Some(2008),
        aliases: vec![],
        tmdb_id: Some("1396".into()),
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    let movie = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: "The Matrix".into(),
        original_title: None,
        year: Some(1999),
        aliases: vec![],
        tmdb_id: Some("603".into()),
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&tv).unwrap();
    store.insert_media(&movie).unwrap();

    let sub_tv = Subscribe {
        id: SubscribeId::new(),
        user_id: owner.id,
        media_id: tv.id,
        coverage: Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: Some(7),
        },
        fetch_mode: FetchMode::Both,
        filter_id,
        wash_cut: false,
        wash_cut_filter_id: None,
        keep_old_versions: false,
        full_season_pack: false,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
    };
    let sub_movie = Subscribe {
        id: SubscribeId::new(),
        coverage: Coverage::Movie,
        media_id: movie.id,
        ..sub_tv.clone()
    };
    store.insert_subscribe(&sub_tv).unwrap();
    store.insert_subscribe(&sub_movie).unwrap();

    let grants = vec![
        PluginGrant {
            capability: "read:subscribes".into(),
            scope: PluginGrantScope::Global,
            sensitive: false,
        },
        PluginGrant {
            capability: "read:catalog".into(),
            scope: PluginGrantScope::Global,
            sensitive: false,
        },
    ];
    let plugin = enable_plugin(&store, "cm.subscribe-reminder", &grants);
    let ports = StoreHostPorts::default();
    let (inv, _g) = register_task_inv(
        &ports,
        &state,
        &plugin,
        grants,
        PluginSubject::Task {
            plugin_id: "cm.subscribe-reminder".into(),
            task_id: "check-updates".into(),
        },
    );

    let page = ports
        .subscribe_list_details(
            &inv,
            PageRequest {
                cursor: None,
                limit: 10,
            },
        )
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(page.next_cursor.is_none());
    let tv_row = page.items.iter().find(|i| i.kind == "tv").unwrap();
    assert_eq!(tv_row.title, "Breaking Bad");
    assert_eq!(tv_row.tmdb_id.as_deref(), Some("1396"));
    assert_eq!(tv_row.season, Some(1));
    assert_eq!(tv_row.episode_from, Some(1));
    assert_eq!(tv_row.episode_to, Some(7));

    let eps = ports.catalog_season_episodes(&inv, "1396", 1).unwrap();
    assert_eq!(eps.len(), 1);
    assert_eq!(eps[0].episode_number, 5);
    assert_eq!(eps[0].air_date.as_deref(), Some("2026-12-25"));
    assert_eq!(eps[0].name.as_deref(), Some("Gray Matter"));

    let rel = ports.catalog_movie_release(&inv, "603").unwrap();
    assert_eq!(rel.as_deref(), Some("2026-12-25"));

    // Pagination works with limit=1.
    let p1 = ports
        .subscribe_list_details(
            &inv,
            PageRequest {
                cursor: None,
                limit: 1,
            },
        )
        .unwrap();
    assert_eq!(p1.items.len(), 1);
    assert!(p1.next_cursor.is_some());
    let p2 = ports
        .subscribe_list_details(
            &inv,
            PageRequest {
                cursor: p1.next_cursor,
                limit: 1,
            },
        )
        .unwrap();
    assert_eq!(p2.items.len(), 1);
    assert_ne!(p1.items[0].id, p2.items[0].id);

    // Without grants, both ports deny access.
    let (denied_inv, _dg) = register_task_inv(
        &ports,
        &state,
        &plugin,
        vec![],
        PluginSubject::Task {
            plugin_id: "cm.subscribe-reminder".into(),
            task_id: "check-updates".into(),
        },
    );
    assert_eq!(
        ports
            .subscribe_list_details(
                &denied_inv,
                PageRequest {
                    cursor: None,
                    limit: 10
                }
            )
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        ports
            .catalog_season_episodes(&denied_inv, "1396", 1)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
}

#[test]
fn catalog_season_episodes_falls_back_to_cache_on_live_error() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(store::Store::open(dir.path().join("data")).unwrap());
    let dl = Arc::new(downloader::MemoryDownloader::new(dir.path().join("dl")));
    let mut episode_errors = HashMap::new();
    episode_errors.insert(("1396".into(), 1), "tmdb timeout".into());
    episode_errors.insert(("9999".into(), 1), "tmdb timeout".into());
    let mut cached_episodes = HashMap::new();
    cached_episodes.insert(
        ("1396".into(), 1),
        vec![media::SeasonEpisode {
            episode_number: 3,
            air_date: Some("2026-12-25".into()),
        }],
    );
    let state = crate::ApiState::new_arc(
        store.clone(),
        "tok".into(),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(StatsMapFetcher {
            calls: Mutex::new(0),
            body: Mutex::new(String::new()),
        }),
        dl,
    )
    .unwrap()
    .with_catalog(Arc::new(FakeCatalog {
        episodes: HashMap::new(),
        episode_errors,
        cached_episodes,
        movie_releases: HashMap::new(),
    }));

    let grants = vec![PluginGrant {
        capability: "read:catalog".into(),
        scope: PluginGrantScope::Global,
        sensitive: false,
    }];
    let plugin = enable_plugin(&store, "cm.subscribe-reminder", &grants);
    let ports = StoreHostPorts::default();
    let (inv, _g) = register_task_inv(
        &ports,
        &state,
        &plugin,
        grants,
        PluginSubject::Task {
            plugin_id: "cm.subscribe-reminder".into(),
            task_id: "check-updates".into(),
        },
    );

    // Live error with non-empty cache returns cached episodes.
    let eps = ports.catalog_season_episodes(&inv, "1396", 1).unwrap();
    assert_eq!(eps.len(), 1);
    assert_eq!(eps[0].episode_number, 3);
    assert_eq!(eps[0].air_date.as_deref(), Some("2026-12-25"));
    assert_eq!(eps[0].name, None);

    // Live error with missing cache still surfaces Upstream error.
    let err = ports.catalog_season_episodes(&inv, "9999", 1).unwrap_err();
    assert_eq!(err.code, ErrorCode::Upstream);
}
