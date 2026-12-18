//! Instance-owned cloud lookup configuration and bounded negative / rate-limit state.
use crate::theintrodb::{LookupError, RateLimitScope, TheIntroDbClient};

pub trait ClientFactory: Send + Sync {
    fn create(&self, api_key: Option<String>) -> TheIntroDbClient;
}

pub(crate) struct HttpClientFactory;
impl ClientFactory for HttpClientFactory {
    fn create(&self, api_key: Option<String>) -> TheIntroDbClient {
        TheIntroDbClient::new(api_key)
    }
}

use crate::{ScrapeStoreExt, Store};
use domain::{FileVersion, LedgerId, MediaKind, UnitKey};
use parking_lot::Mutex;
use std::collections::HashMap;
use store::StoredFileMarker;

const DEFAULT_NEGATIVE_TTL_MS: i64 = 300_000;
const UNAUTHORIZED_COOLDOWN_MS: i64 = 3_600_000;
const TRANSIENT_COOLDOWN_MS: i64 = 60_000;

#[derive(Clone, PartialEq, Eq, Hash)]
struct FlightTarget {
    file_id: LedgerId,
    version: FileVersion,
    unit: UnitKey,
    media_id: domain::MediaId,
    tmdb_id: String,
}

#[derive(Default)]
pub(crate) struct InFlight(Mutex<std::collections::HashSet<FlightTarget>>);

pub(crate) struct InFlightSnapshot(std::collections::HashSet<FlightTarget>);

impl InFlight {
    fn insert(&self, target: FlightTarget) -> bool {
        self.0.lock().insert(target)
    }

    fn remove(&self, target: &FlightTarget) {
        self.0.lock().remove(target);
    }

    /// Capture the bounded in-flight set before admitting the Store read. A
    /// publisher may leave the live set while the poll still has its old SQLite snapshot.
    pub(crate) fn snapshot(&self) -> InFlightSnapshot {
        InFlightSnapshot(self.0.lock().clone())
    }

    pub(crate) fn was_or_is_active(
        &self,
        before_read: &InFlightSnapshot,
        file_id: LedgerId,
        version: &FileVersion,
        unit: UnitKey,
        media_id: domain::MediaId,
        tmdb_id: &str,
    ) -> bool {
        let target = FlightTarget {
            file_id,
            version: version.clone(),
            unit,
            media_id,
            tmdb_id: tmdb_id.to_string(),
        };
        before_read.0.contains(&target) || self.0.lock().contains(&target)
    }
}

pub(crate) struct CloudLookupEligibility<'a> {
    pub(crate) client: &'a TheIntroDbClient,
    pub(crate) negative: &'a NegativeCache,
    pub(crate) file_id: LedgerId,
    pub(crate) version: &'a FileVersion,
    pub(crate) unit: UnitKey,
    pub(crate) unit_count: usize,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) media_kind: MediaKind,
    pub(crate) tmdb_id: Option<&'a str>,
    pub(crate) detect_intros: bool,
    pub(crate) has_marker: bool,
    pub(crate) now_ms: i64,
    pub(crate) force_refresh: bool,
}

pub(crate) fn cloud_lookup_eligible(check: CloudLookupEligibility<'_>) -> bool {
    let Some(duration_ms) = check.duration_ms.filter(|&d| d > 0) else {
        return false;
    };
    if !check.detect_intros
        || check.has_marker
        || check.media_kind != MediaKind::Tv
        || check.unit_count != 1
        || check.unit.episode_coordinates().is_none()
    {
        return false;
    }
    let Some(tmdb_id) = check.tmdb_id else {
        return false;
    };
    let cooldown_scope = check.client.cooldown_scope();
    if check.negative.is_cooling_down(cooldown_scope, check.now_ms) {
        return false;
    }
    let coords = check.unit.episode_coordinates();
    let item_key = ItemRateLimitKey {
        cooldown_scope,
        kind: check.media_kind,
        tmdb_id: tmdb_id.to_string(),
        season: coords.map(|(s, _)| s),
        episode: coords.map(|(_, e)| e),
    };
    if check
        .negative
        .item_cooldown_state(&item_key, check.now_ms)
        .is_some()
    {
        return false;
    }
    if check.force_refresh {
        return true;
    }
    let key = LookupKey {
        file_id: check.file_id,
        version: check.version.clone(),
        unit: check.unit,
        duration_ms: Some(duration_ms),
        tmdb_id: tmdb_id.to_string(),
        configuration: check.client.cache_scope(),
    };
    !check.negative.contains(&key, check.now_ms)
}

pub(crate) fn session_needs_cloud_lookup(
    store: &Store,
    factory: &dyn ClientFactory,
    negative: &NegativeCache,
    now_ms: i64,
    coverage: &domain::FileCoverage,
    unit: UnitKey,
    media: &domain::Media,
    has_marker: bool,
) -> bool {
    if coverage.file.duration_ms.filter(|&d| d > 0).is_none()
        || has_marker
        || media.kind != MediaKind::Tv
        || coverage.units.len() != 1
        || unit.episode_coordinates().is_none()
        || media.tmdb_id.is_none()
    {
        return false;
    }
    let library_id = coverage.file.library_id.to_string();
    let detect_intros = store
        .get_library(&library_id)
        .ok()
        .flatten()
        .is_some_and(|library| library.detect_intros);
    if !detect_intros {
        return false;
    }
    let Some(client) = configured_client(store, factory) else {
        return false;
    };
    cloud_lookup_eligible(CloudLookupEligibility {
        client: &client,
        negative,
        file_id: coverage.file.file_id,
        version: &coverage.file.version,
        unit,
        unit_count: coverage.units.len(),
        duration_ms: coverage.file.duration_ms,
        media_kind: media.kind,
        tmdb_id: media.tmdb_id.as_deref(),
        detect_intros,
        has_marker,
        now_ms,
        force_refresh: false,
    })
}

pub(crate) struct CloudLookupRequest<'a> {
    pub(crate) client: &'a TheIntroDbClient,
    pub(crate) negative: &'a NegativeCache,
    pub(crate) file_id: LedgerId,
    pub(crate) version: &'a FileVersion,
    pub(crate) unit: UnitKey,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) media_title: &'a str,
    pub(crate) tmdb_id: &'a str,
    pub(crate) clock: &'a dyn crate::playback_events::PlaybackClock,
    pub(crate) force_refresh: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloudCooldownReason {
    Unauthorized(u16),
    RateLimited,
    Upstream,
}

#[derive(Clone, Debug)]
pub(crate) enum ExplicitCloudLookupError {
    Unauthorized {
        status: u16,
        retry_after_secs: u64,
    },
    RateLimited {
        retry_after_secs: u64,
    },
    UpstreamUnavailable {
        message: String,
        retry_after_secs: Option<u64>,
    },
}

fn ceil_secs(ms: i64) -> u64 {
    ((ms.max(1) + 999) / 1000).max(1) as u64
}

fn cooldown_error(reason: CloudCooldownReason, remaining_ms: i64) -> ExplicitCloudLookupError {
    let retry_after_secs = ceil_secs(remaining_ms);
    match reason {
        CloudCooldownReason::Unauthorized(status) => ExplicitCloudLookupError::Unauthorized {
            status,
            retry_after_secs,
        },
        CloudCooldownReason::RateLimited => {
            ExplicitCloudLookupError::RateLimited { retry_after_secs }
        }
        CloudCooldownReason::Upstream => ExplicitCloudLookupError::UpstreamUnavailable {
            message: "TheIntroDB 上游处于冷却期，请稍后重试".into(),
            retry_after_secs: Some(retry_after_secs),
        },
    }
}

pub(crate) fn lookup_cloud_marker(req: CloudLookupRequest<'_>) -> Option<StoredFileMarker> {
    lookup_cloud_marker_for_kind(req, MediaKind::Tv)
}

pub(crate) fn lookup_cloud_marker_for_kind(
    req: CloudLookupRequest<'_>,
    kind: MediaKind,
) -> Option<StoredFileMarker> {
    lookup_cloud_marker_explicit(req, kind).ok().flatten()
}

pub(crate) fn lookup_cloud_marker_explicit(
    req: CloudLookupRequest<'_>,
    kind: MediaKind,
) -> Result<Option<StoredFileMarker>, ExplicitCloudLookupError> {
    let coords = match kind {
        MediaKind::Tv => match req.unit.episode_coordinates() {
            Some(c) => Some(c),
            None => return Ok(None),
        },
        MediaKind::Movie if req.unit.is_whole() => None,
        _ => return Ok(None),
    };
    let (log_season, log_ep) = coords.unwrap_or((0, 0));
    let Some(duration) = req.duration_ms.filter(|&d| d > 0) else {
        return Ok(None);
    };
    let cooldown_scope = req.client.cooldown_scope();
    let item_key = ItemRateLimitKey {
        cooldown_scope,
        kind,
        tmdb_id: req.tmdb_id.to_string(),
        season: coords.map(|(s, _)| s),
        episode: coords.map(|(_, e)| e),
    };
    let key = LookupKey {
        file_id: req.file_id,
        version: req.version.clone(),
        unit: req.unit,
        duration_ms: Some(duration),
        tmdb_id: req.tmdb_id.to_string(),
        configuration: req.client.cache_scope(),
    };
    let admitted_at_ms = req.clock.now_ms();
    if let Some((reason, remaining_ms)) =
        req.negative.cooldown_state(cooldown_scope, admitted_at_ms)
    {
        return Err(cooldown_error(reason, remaining_ms));
    }
    if let Some((reason, remaining_ms)) =
        req.negative.item_cooldown_state(&item_key, admitted_at_ms)
    {
        return Err(cooldown_error(reason, remaining_ms));
    }
    if !req.force_refresh && req.negative.contains(&key, admitted_at_ms) {
        return Ok(None);
    }
    let lookup = match coords {
        Some((season, episode)) => {
            req.client
                .get_episode_markers(req.tmdb_id, season, episode, Some(duration))
        }
        None => req.client.get_movie_markers(req.tmdb_id, Some(duration)),
    };
    let completed_at_ms = req.clock.now_ms();
    let candidate = match lookup {
        Ok(Some(candidate)) => candidate,
        Ok(None) => {
            req.negative.insert(key, completed_at_ms);
            return Ok(None);
        }
        Err(error) => {
            let explicit_err = classify_explicit_error(&error);
            record_lookup_error(
                req.negative,
                cooldown_scope,
                item_key,
                key,
                req.media_title,
                log_season,
                log_ep,
                completed_at_ms,
                error,
            );
            return match explicit_err {
                Some(err) => Err(err),
                None => Ok(None),
            };
        }
    };
    let Some(marker) = validate_cloud_candidate(&req, duration, &candidate) else {
        req.negative.insert(key, completed_at_ms);
        return Ok(None);
    };
    Ok(Some(marker))
}

fn validate_cloud_candidate(
    req: &CloudLookupRequest<'_>,
    duration: i64,
    candidate: &crate::theintrodb::MarkerResult,
) -> Option<StoredFileMarker> {
    let group_duration = candidate.group_duration_ms.filter(|d| *d > 0)?;
    // v4 selects within five minutes, but silently falls back to the most
    // popular release when no cluster matches. Reject that fallback ourselves.
    if group_duration.abs_diff(duration) > 300_000 {
        tracing::warn!(
            file_id = %req.file_id,
            duration,
            group_duration,
            "TheIntroDB release duration does not match this file; candidate was not adopted"
        );
        return None;
    }
    let intro = candidate.intro_start_ms.zip(candidate.intro_end_ms);
    let outro = candidate
        .outro_start_ms
        .map(|start| (start, candidate.outro_end_ms.unwrap_or(duration)));
    if intro
        .into_iter()
        .chain(outro)
        .any(|(start, end)| start < 0 || end <= start || end > duration)
        || intro
            .zip(outro)
            .is_some_and(|((_, end), (start, _))| end > start)
    {
        tracing::warn!(
            file_id = %req.file_id,
            "TheIntroDB candidate exceeds this file or has conflicting ranges"
        );
        return None;
    }
    Some(StoredFileMarker {
        file_id: req.file_id,
        version: req.version.clone(),
        unit: req.unit,
        intro_start_ms: intro.map(|(s, _)| s),
        intro_end_ms: intro.map(|(_, e)| e),
        outro_start_ms: outro.map(|(s, _)| s),
        outro_end_ms: outro.map(|(_, e)| e),
        source: "theintrodb".into(),
        locked: false,
        updated_at: 0,
    })
}

fn classify_explicit_error(error: &LookupError) -> Option<ExplicitCloudLookupError> {
    match error {
        LookupError::Unauthorized(status) => Some(ExplicitCloudLookupError::Unauthorized {
            status: *status,
            retry_after_secs: ceil_secs(UNAUTHORIZED_COOLDOWN_MS),
        }),
        LookupError::RateLimited { retry_after_ms, .. } => {
            Some(ExplicitCloudLookupError::RateLimited {
                retry_after_secs: ceil_secs(*retry_after_ms),
            })
        }
        LookupError::Http(status) => Some(ExplicitCloudLookupError::UpstreamUnavailable {
            message: format!("TheIntroDB 上游返回 HTTP {status}"),
            retry_after_secs: (*status >= 500).then_some(ceil_secs(TRANSIENT_COOLDOWN_MS)),
        }),
        LookupError::Transport(_) | LookupError::Response(_) => {
            Some(ExplicitCloudLookupError::UpstreamUnavailable {
                message: error.to_string(),
                retry_after_secs: Some(ceil_secs(TRANSIENT_COOLDOWN_MS)),
            })
        }
        LookupError::EpisodeNotFound
        | LookupError::MediaNotFound
        | LookupError::Coordinates
        | LookupError::Boundaries => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn record_lookup_error(
    negative: &NegativeCache,
    cooldown_scope: u64,
    item_key: ItemRateLimitKey,
    key: LookupKey,
    title: &str,
    season: u32,
    episode: u32,
    now_ms: i64,
    error: LookupError,
) {
    match &error {
        LookupError::RateLimited {
            scope: RateLimitScope::SpecificMedia,
            retry_after_ms,
        } => {
            tracing::warn!(%error, title, season, episode, "TheIntroDB 单剧集查询频次超限，暂缓重试");
            negative.trip_item_cooldown(
                item_key,
                now_ms,
                *retry_after_ms,
                CloudCooldownReason::RateLimited,
            );
        }
        LookupError::RateLimited {
            scope: rl_scope,
            retry_after_ms,
        } => {
            tracing::warn!(%error, ?rl_scope, retry_after_ms, title, season, episode, "TheIntroDB 触发限流/配额熔断，进入全局冷却");
            negative.trip_cooldown_with_reason(
                cooldown_scope,
                now_ms,
                *retry_after_ms,
                CloudCooldownReason::RateLimited,
            );
        }
        LookupError::Unauthorized(status) => {
            tracing::warn!(
                status,
                title,
                season,
                episode,
                "TheIntroDB API Key 认证失败，冷却 1 小时"
            );
            negative.trip_cooldown_with_reason(
                cooldown_scope,
                now_ms,
                UNAUTHORIZED_COOLDOWN_MS,
                CloudCooldownReason::Unauthorized(*status),
            );
        }
        LookupError::Http(status) if *status >= 500 => {
            tracing::warn!(
                status,
                title,
                season,
                episode,
                "TheIntroDB 上游异常，短冷却 60 秒"
            );
            negative.trip_cooldown_with_reason(
                cooldown_scope,
                now_ms,
                TRANSIENT_COOLDOWN_MS,
                CloudCooldownReason::Upstream,
            );
        }
        LookupError::Transport(_) => {
            tracing::warn!(%error, title, season, episode, "TheIntroDB 网络失败，短冷却 60 秒");
            negative.trip_cooldown_with_reason(
                cooldown_scope,
                now_ms,
                TRANSIENT_COOLDOWN_MS,
                CloudCooldownReason::Upstream,
            );
        }
        LookupError::EpisodeNotFound
        | LookupError::MediaNotFound
        | LookupError::Coordinates
        | LookupError::Boundaries => {
            tracing::warn!(%error, title, season, episode, "查询 TheIntroDB 无匹配结果，写入负缓存");
            negative.insert(key, now_ms);
        }
        LookupError::Http(_) | LookupError::Response(_) => {
            tracing::warn!(%error, title, season, episode, "查询 TheIntroDB 失败");
        }
    }
}

struct FlightGuard {
    registry: std::sync::Arc<InFlight>,
    target: FlightTarget,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.registry.remove(&self.target);
    }
}

pub(crate) fn configured_client(
    store: &Store,
    factory: &dyn ClientFactory,
) -> Option<TheIntroDbClient> {
    let revision = store.raw_scrape_settings().ok()?.revision;
    let effective = store.get_scrape_config().ok()?.effective;
    effective.theintrodb_enabled.then(|| {
        factory
            .create(effective.theintrodb_api_key)
            .with_configuration_revision(revision)
    })
}

pub(crate) fn schedule_file_lookup(
    state: crate::management::ApiState,
    file: domain::LibraryFile,
    unit: UnitKey,
    media: domain::Media,
) {
    let target = FlightTarget {
        file_id: file.file_id,
        version: file.version.clone(),
        unit,
        media_id: media.id,
        tmdb_id: media.tmdb_id.clone().unwrap_or_default(),
    };
    let Ok(reservation) = state.chapter_work.try_reserve() else {
        tracing::debug!(file_id=%file.file_id, "chapter lookup skipped: background capacity is full");
        return;
    };
    if !state.theintrodb_inflight.insert(target.clone()) {
        return;
    }
    let guard = FlightGuard {
        registry: state.theintrodb_inflight.clone(),
        target,
    };
    tokio::spawn(async move {
        let _guard = guard;
        let factory = state.theintrodb_factory.clone();
        let current_file = file.clone();
        let current = crate::http::store_wait::store_read(
            &state,
            &[store::Db::Library, store::Db::App],
            move |store| {
                let row = store
                    .file_coverage_by_id(current_file.file_id)
                    .ok()
                    .flatten()?;
                if row.file.version != current_file.version
                    || row.file.media_id != media.id
                    || !row.units.contains(&unit)
                    || row.file.presence != domain::FilePresence::Present
                    || row.file.publication != domain::FilePublication::Published
                {
                    return None;
                }
                let current_media = store.get_media(row.file.media_id).ok().flatten()?;
                if current_media.kind != media.kind || current_media.tmdb_id != media.tmdb_id {
                    return None;
                }
                let client = configured_client(store, factory.as_ref());
                Some((row, current_media, client))
            },
        )
        .await;
        let Ok(Some((row, media, client))) = current else {
            return;
        };
        let _ = crate::marker_resolver::resolve_item_chapters_reserved(
            &state,
            &row,
            unit,
            &media,
            client,
            reservation,
        )
        .await;
    });
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct LookupKey {
    pub file_id: LedgerId,
    pub version: FileVersion,
    pub unit: UnitKey,
    pub duration_ms: Option<i64>,
    pub tmdb_id: String,
    pub configuration: u64,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ItemRateLimitKey {
    cooldown_scope: u64,
    kind: MediaKind,
    tmdb_id: String,
    season: Option<u32>,
    episode: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
struct CooldownEntry {
    expires_at_ms: i64,
    reason: CloudCooldownReason,
}

#[derive(Default)]
struct NegativeState {
    entries: HashMap<LookupKey, i64>,
    cooldowns: HashMap<u64, CooldownEntry>,
    item_cooldowns: HashMap<ItemRateLimitKey, CooldownEntry>,
}

#[derive(Default)]
pub(crate) struct NegativeCache(Mutex<NegativeState>);

impl NegativeCache {
    pub(crate) fn contains(&self, key: &LookupKey, now_ms: i64) -> bool {
        let mut cache = self.0.lock();
        if cache
            .entries
            .get(key)
            .is_some_and(|expires| *expires > now_ms)
        {
            return true;
        }
        cache.entries.remove(key);
        false
    }

    pub(crate) fn insert(&self, key: LookupKey, now_ms: i64) {
        self.insert_with_ttl(key, now_ms, DEFAULT_NEGATIVE_TTL_MS);
    }

    pub(crate) fn insert_with_ttl(&self, key: LookupKey, now_ms: i64, ttl_ms: i64) {
        let mut cache = self.0.lock();
        cache.entries.retain(|_, expires| *expires > now_ms);
        if cache.entries.len() >= 4096
            && let Some(oldest) = cache
                .entries
                .iter()
                .min_by_key(|(_, expires)| *expires)
                .map(|(key, _)| key.clone())
        {
            cache.entries.remove(&oldest);
        }
        cache
            .entries
            .insert(key, now_ms.saturating_add(ttl_ms.max(1)));
    }

    pub(crate) fn is_cooling_down(&self, scope: u64, now_ms: i64) -> bool {
        self.cooldown_state(scope, now_ms).is_some()
    }

    pub(crate) fn cooldown_state(
        &self,
        scope: u64,
        now_ms: i64,
    ) -> Option<(CloudCooldownReason, i64)> {
        let mut cache = self.0.lock();
        if let Some(entry) = cache.cooldowns.get(&scope).copied()
            && entry.expires_at_ms > now_ms
        {
            return Some((entry.reason, entry.expires_at_ms - now_ms));
        }
        cache.cooldowns.remove(&scope);
        None
    }

    pub(crate) fn trip_cooldown_with_reason(
        &self,
        scope: u64,
        now_ms: i64,
        ttl_ms: i64,
        reason: CloudCooldownReason,
    ) {
        let mut cache = self.0.lock();
        cache
            .cooldowns
            .retain(|_, entry| entry.expires_at_ms > now_ms);
        if cache.cooldowns.len() >= 64
            && !cache.cooldowns.contains_key(&scope)
            && let Some(oldest) = cache
                .cooldowns
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at_ms)
                .map(|(k, _)| *k)
        {
            cache.cooldowns.remove(&oldest);
        }
        let target = now_ms.saturating_add(ttl_ms.max(1));
        cache
            .cooldowns
            .entry(scope)
            .and_modify(|entry| {
                if target >= entry.expires_at_ms {
                    entry.expires_at_ms = target;
                    entry.reason = reason;
                }
            })
            .or_insert(CooldownEntry {
                expires_at_ms: target,
                reason,
            });
    }

    fn item_cooldown_state(
        &self,
        key: &ItemRateLimitKey,
        now_ms: i64,
    ) -> Option<(CloudCooldownReason, i64)> {
        let mut cache = self.0.lock();
        if let Some(entry) = cache.item_cooldowns.get(key).copied()
            && entry.expires_at_ms > now_ms
        {
            return Some((entry.reason, entry.expires_at_ms - now_ms));
        }
        cache.item_cooldowns.remove(key);
        None
    }

    fn trip_item_cooldown(
        &self,
        key: ItemRateLimitKey,
        now_ms: i64,
        ttl_ms: i64,
        reason: CloudCooldownReason,
    ) {
        let mut cache = self.0.lock();
        cache
            .item_cooldowns
            .retain(|_, entry| entry.expires_at_ms > now_ms);
        if cache.item_cooldowns.len() >= 4096
            && !cache.item_cooldowns.contains_key(&key)
            && let Some(oldest) = cache
                .item_cooldowns
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at_ms)
                .map(|(k, _)| k.clone())
        {
            cache.item_cooldowns.remove(&oldest);
        }
        let target = now_ms.saturating_add(ttl_ms.max(1));
        cache
            .item_cooldowns
            .entry(key)
            .and_modify(|entry| {
                if target >= entry.expires_at_ms {
                    entry.expires_at_ms = target;
                    entry.reason = reason;
                }
            })
            .or_insert(CooldownEntry {
                expires_at_ms: target,
                reason,
            });
    }

    pub(crate) fn invalidate(&self, file: LedgerId) {
        let mut cache = self.0.lock();
        cache.entries.retain(|key, _| key.file_id != file);
    }
}
