use domain::{Media, UserId};
use media_server::provider::{PlaybackClientInfo, PlaybackEvent};
use tokio::time::{Instant, timeout_at};

use crate::store::{SessionRow, Store, UNIT_WHOLE};

use super::ApiServerProvider;

pub(super) struct PlaybackTarget {
    pub(super) media: Media,
    pub(super) ledger_id: String,
    pub(crate) season: i32,
    pub(crate) episode: i32,
    pub(crate) file: domain::LibraryFile,
    duration_ms: Option<i64>,
}

pub(super) fn resolve_target(
    provider: &ApiServerProvider,
    user_id: UserId,
    id: &str,
    source: Option<&domain::PhysicalSourceId>,
) -> Result<Option<PlaybackTarget>, String> {
    let entry = provider.bounded_reader(&[store::Db::Library, store::Db::App], |store| {
        super::items::resolve_entry_with_source(store, Some(user_id), id, source)
    })?;
    let Some(entry) = entry else {
        return Ok(None);
    };
    let (season, episode) = (entry.unit.0, entry.unit.1);
    // Duration belongs to the physical source: prefer the probed duration of this file and
    // only fall back to a stored user value recorded against the same source.
    let duration_ms = match entry.file.duration_ms.filter(|d| *d > 0) {
        Some(duration) => Some(duration),
        None => {
            let item = if season == crate::store::UNIT_WHOLE {
                domain::TypedItemId::Work(entry.media.id)
            } else {
                domain::TypedItemId::Unit {
                    media: entry.media.id,
                    key: domain::UnitKey::new(season, episode),
                }
            };
            let source = domain::PhysicalSourceId {
                file_id: entry.file.file_id,
                revision: entry.file.version.revision,
            };
            let resolved = provider.bounded_reader(
                &[store::Db::Library, store::Db::App],
                |store| match store.resolve_playback(user_id, &item, Some(&source), None) {
                    Ok(resolved) => Ok(Some(resolved)),
                    Err(store::StoreError::Missing(_) | store::StoreError::Protected(_)) => {
                        Ok(None)
                    }
                    Err(error) => Err(error.to_string()),
                },
            )?;
            let Some(resolved) = resolved else {
                return Ok(None);
            };
            (resolved.target.file.file_id == source.file_id
                && resolved.target.file.version.revision == source.revision)
                .then_some(resolved.duration_ms)
                .flatten()
        }
    };
    Ok(Some(PlaybackTarget {
        media: entry.media,
        ledger_id: entry.file.file_id.to_string(),
        season,
        episode,
        file: entry.file,
        duration_ms,
    }))
}

pub(super) fn lookup_active_session_id(
    provider: &ApiServerProvider,
    user_id: UserId,
    device_id: &str,
) -> Result<Option<String>, String> {
    provider.bounded_reader(&[store::Db::Library], |store| {
        Ok(store
            .get_session(user_id, device_id)
            .map_err(|e| e.to_string())?
            .and_then(|s| s.play_session_id))
    })
}

fn resolve_strm_local_target(
    provider: &ApiServerProvider,
    user_id: UserId,
    device_id: &str,
    session_id: &str,
    id: &str,
    source: Option<&domain::PhysicalSourceId>,
) -> Result<Option<PlaybackTarget>, String> {
    let Some(entry) =
        provider.resolve_active_strm_local_entry(user_id, device_id, session_id, id, source)?
    else {
        return Ok(None);
    };
    let duration_ms = entry.file.duration_ms.filter(|d| *d > 0);
    Ok(Some(PlaybackTarget {
        media: entry.media,
        ledger_id: entry.file.file_id.to_string(),
        season: entry.unit.0,
        episode: entry.unit.1,
        file: entry.file,
        duration_ms,
    }))
}

fn resolve_implicit_strm_local_target(
    provider: &ApiServerProvider,
    user_id: UserId,
    device_id: &str,
    id: &str,
) -> Result<Option<PlaybackTarget>, String> {
    let Some(session_id) = lookup_active_session_id(provider, user_id, device_id)? else {
        return Ok(None);
    };
    resolve_strm_local_target(provider, user_id, device_id, &session_id, id, None)
}

fn resolve_event_target(
    provider: &ApiServerProvider,
    user_id: UserId,
    id: &str,
    client: &PlaybackClientInfo,
    event: PlaybackEvent,
    identity: &media_server::provider::PlaybackEventIdentity,
    source: Option<&domain::PhysicalSourceId>,
) -> Result<Option<PlaybackTarget>, String> {
    if identity.play_session_id.is_none()
        && identity.media_source_id.is_none()
        && matches!(event, PlaybackEvent::Progress | PlaybackEvent::Stopped)
    {
        if provider.is_device_revoked_sync(user_id, &client.device_id)? {
            return Ok(None);
        }
        if let Some(target) =
            resolve_implicit_strm_local_target(provider, user_id, &client.device_id, id)?
        {
            return Ok(Some(target));
        }
    }
    if let Some(target) = resolve_target(provider, user_id, id, source)? {
        return Ok(Some(target));
    }
    let active_sid = match identity.play_session_id.as_deref() {
        Some(sid) => Some(sid.to_string()),
        None if matches!(event, PlaybackEvent::Progress | PlaybackEvent::Stopped) => {
            if provider.is_device_revoked_sync(user_id, &client.device_id)? {
                return Ok(None);
            }
            lookup_active_session_id(provider, user_id, &client.device_id)?
        }
        None => None,
    };
    let Some(session_id) = active_sid.as_deref() else {
        return Ok(None);
    };
    if identity.play_session_id.is_some()
        && provider.is_device_revoked_sync(user_id, &client.device_id)?
    {
        return Ok(None);
    }
    resolve_strm_local_target(provider, user_id, &client.device_id, session_id, id, source)
}

pub(super) fn report_event(
    provider: &ApiServerProvider,
    user_id: UserId,
    id: &str,
    position_ms: Option<i64>,
    paused: bool,
    client: PlaybackClientInfo,
    event: PlaybackEvent,
    identity: media_server::provider::PlaybackEventIdentity,
) -> Result<(), String> {
    let bound_source = if identity.media_source_id.is_none() {
        if let Some(session_id) = identity.play_session_id.as_deref() {
            let Some(source) =
                provider.session_physical_source(user_id, Some(&client.device_id), session_id)?
            else {
                return Ok(());
            };
            Some(source)
        } else {
            None
        }
    } else {
        None
    };
    let source = identity.media_source_id.as_ref().or(bound_source.as_ref());
    let Some(target) =
        resolve_event_target(provider, user_id, id, &client, event, &identity, source)?
    else {
        return Ok(());
    };
    let now_ms = provider.state.playback_clock.now_ms();
    let committed = provider.bounded_write_store(|store| {
    if store
        .is_device_revoked(user_id, &client.device_id)
        .map_err(|error| error.to_string())?
    {
        tracing::warn!(%user_id, device_id = %client.device_id, "Revoked device Jellyfin playback event ignored");
        return Ok(false);
    }
    let request = ProtocolEvent {
        user_id,
        target: &target,
        client: &client,
        event,
        identity: &identity,
        now: now_ms / 1000,
    };
    let Some((sid, binding)) = request.bound_session(store)? else {
        return Ok(false);
    };
    let Some(bound) = request.bound_event(sid, binding, position_ms, paused) else {
        return Ok(false);
    };
    let applied = match store.commit_playback_event(&bound, now_ms) {
        Ok(store::playback::EventOutcome::Applied) => {
            tracing::debug!(session_id=%bound.session_id,"Jellyfin Playback event committed");
            true
        }
        Ok(store::playback::EventOutcome::IgnoredStale) => {
            tracing::warn!(session_id=%bound.session_id,"Stale Jellyfin Playback event ignored");
            false
        }
        Err(store::StoreError::Protected(error) | store::StoreError::Missing(error)) => {
            tracing::warn!(session_id=%bound.session_id, %error, "Jellyfin Playback event ignored due to protected/missing target");
            false
        }
        Err(error) => {
            tracing::error!(session_id=%bound.session_id,%error,"Jellyfin Playback event failed");
            return Err(error.to_string());
        }
    };
    Ok(applied)
    })?;
    if committed && matches!(event, PlaybackEvent::Playing) {
        enqueue_playback_metadata_probe(&provider.state, &target.file);
    }
    Ok(())
}

/// Offer only after the protocol route has prepared successful playable bytes.
pub(super) fn resolved_video_stream(
    state: crate::management::ApiState,
    source: super::stream_binding::BoundStreamSource,
) -> media_server::provider::ResolvedVideoStream {
    let super::stream_binding::BoundStreamSource {
        file,
        is_strm,
        verified_local,
    } = source;
    media_server::provider::ResolvedVideoStream {
        path: file.path.clone(),
        is_strm,
        verified_local,
        on_playback: Some(Box::new(move || {
            let Ok(budget) = state.http_work.try_reserve() else {
                return;
            };
            tokio::spawn(async move {
                if let Err(error) = budget
                    .run_to_completion(move || enqueue_playback_metadata_probe(&state, &file))
                    .await
                {
                    tracing::debug!(%error, "Jellyfin 取流的媒体信息触发已跳过");
                }
            });
        })),
    }
}

/// Maximum time `PlaybackInfo` waits for an unprobed item's high-priority metadata probe
/// before returning the original snapshot without blocking playback startup.
const PLAYBACK_INFO_PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

pub(super) async fn await_playback_metadata_if_needed(
    provider: &ApiServerProvider,
    user_id: UserId,
    item_id: &str,
    snapshot: &media_server::provider::MediaItemSnapshot,
) -> Result<Option<media_server::provider::MediaItemSnapshot>, String> {
    if snapshot.is_series
        || snapshot.metadata.tracks.video.is_some()
        || !snapshot.metadata.tracks.audio.is_empty()
    {
        return Ok(None);
    }
    let deadline = Instant::now() + PLAYBACK_INFO_PROBE_WAIT;
    timeout_at(
        deadline,
        refresh_playback_metadata(provider, user_id, item_id, snapshot, deadline),
    )
    .await
    .unwrap_or(Ok(None))
}

async fn refresh_playback_metadata(
    provider: &ApiServerProvider,
    user_id: UserId,
    item_id: &str,
    snapshot: &media_server::provider::MediaItemSnapshot,
    deadline: Instant,
) -> Result<Option<media_server::provider::MediaItemSnapshot>, String> {
    let file = snapshot.file.clone();
    let state = provider.state.clone();
    let _ = provider
        .state
        .http_work
        .run_to_completion(move || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                let _ = state
                    .store
                    .with_read_scope(remaining, || enqueue_playback_metadata_probe(&state, &file));
            }
        })
        .await;
    let ledger_id = snapshot.file.file_id.to_string();
    if !provider
        .state
        .probe
        .wait_for_playback_metadata_until(&ledger_id, &snapshot.file.path, deadline)
        .await
    {
        return Ok(None);
    }
    resolve_single_item_until(provider, user_id, item_id, snapshot, deadline).await
}

fn entry_snapshot_until(
    state: &crate::management::ApiState,
    user_id: UserId,
    item_id: &str,
    deadline: Instant,
) -> Result<Option<media_server::provider::MediaItemSnapshot>, media_server::provider::QueryError> {
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Ok(None);
    }
    super::sync_operations::with_read_deadline(deadline.into_std(), || {
        super::query_lookups::entry_snapshot_query(state, user_id, item_id)
    })
}

async fn resolve_single_item_until(
    provider: &ApiServerProvider,
    user_id: UserId,
    item_id: &str,
    snapshot: &media_server::provider::MediaItemSnapshot,
    deadline: Instant,
) -> Result<Option<media_server::provider::MediaItemSnapshot>, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Ok(None);
    }
    let state = provider.state.clone();
    let id = item_id.to_owned();
    let refreshed = match provider
        .state
        .http_work
        .run(remaining, move || {
            entry_snapshot_until(&state, user_id, &id, deadline)
        })
        .await
    {
        Ok(Ok(Some(item)))
            if !item.is_series
                && item.file.file_id == snapshot.file.file_id
                && item.file.version == snapshot.file.version =>
        {
            item
        }
        Ok(Ok(_))
        | Ok(Err(media_server::provider::QueryError::Unavailable))
        | Err(
            crate::blocking_budget::BlockingError::Busy
            | crate::blocking_budget::BlockingError::Timeout,
        ) => return Ok(None),
        Ok(Err(error)) => return Err(error.to_string()),
        Err(error) => return Err(error.to_string()),
    };
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Ok(None);
    }
    Ok(Some(provider.enrich_single_item(refreshed).await))
}

/// Enqueue pure media-info probing on Jellyfin/Emby playback (matching Web playback:
/// exempt from background metadata queue pause, never triggers intro/outro fingerprinting).
pub(super) fn enqueue_playback_metadata_probe(
    state: &crate::management::ApiState,
    file: &domain::LibraryFile,
) {
    if !state.instance_writable() || state.require_write_admitted().is_err() {
        return;
    }
    let Some(coverage) = state.store.file_coverage_by_id(file.file_id).ok().flatten() else {
        return;
    };
    if coverage.file.version != file.version
        || coverage.file.path != file.path
        || coverage.file.publication != domain::FilePublication::Published
        || coverage.file.presence != domain::FilePresence::Present
        || !state
            .store
            .library_accepts_work(&coverage.file.library_id.to_string())
            .unwrap_or(false)
    {
        return;
    }
    if let Err(error) = state.probe.request_probe(
        &coverage,
        crate::probe_manager::policy::ProbeRequestOrigin::Playback,
    ) {
        tracing::warn!(
            %error,
            file_id = %file.file_id,
            "Jellyfin 播放触发媒体信息探测入队失败，保留后续重试"
        );
    }
}

struct ProtocolEvent<'a> {
    user_id: UserId,
    target: &'a PlaybackTarget,
    client: &'a PlaybackClientInfo,
    event: PlaybackEvent,
    identity: &'a media_server::provider::PlaybackEventIdentity,
    now: i64,
}

impl ProtocolEvent<'_> {
    fn bound_session(
        &self,
        store: &Store,
    ) -> Result<Option<(String, store::PlaySessionBinding)>, String> {
        let prior = store
            .get_session(self.user_id, &self.client.device_id)
            .map_err(|error| error.to_string())?;
        let binding = match &self.identity.play_session_id {
            Some(id) => store
                .play_session_binding(self.user_id, &self.client.device_id, id)
                .map_err(|error| error.to_string())?,
            None => None,
        };
        if let (Some(source), Some(binding)) = (&self.identity.media_source_id, &binding)
            && (binding.ledger_id != source.file_id
                || binding.file_revision != Some(source.revision))
        {
            return Ok(None);
        }
        let kind = match self.event {
            PlaybackEvent::Playing => crate::playback_events::PlaybackEventKind::Start,
            PlaybackEvent::Progress => crate::playback_events::PlaybackEventKind::Progress,
            PlaybackEvent::Stopped => crate::playback_events::PlaybackEventKind::Stop,
        };
        let decision = if self.identity.play_session_id.is_none() {
            classify_protocol_event(prior.as_ref(), self.target, self.event)
        } else {
            crate::playback_events::classify_event_with_target(
                prior.as_ref(),
                binding.as_ref(),
                &crate::playback_events::PlaybackEventIdentity {
                    play_session_id: self.identity.play_session_id.clone(),
                    event_sequence: self.identity.event_sequence,
                },
                self.target.file.file_id,
                Some(domain::UnitKey::new(
                    self.target.season,
                    self.target.episode,
                )),
                kind,
            )
        };
        if decision == crate::playback_events::EventDecision::Ignore {
            return Ok(None);
        }
        let id = if let Some(id) = &self.identity.play_session_id {
            id.clone()
        } else if let Some(id) = self.reusable_session(store, prior.as_ref())? {
            id
        } else if self.event == PlaybackEvent::Playing {
            match store.issue_play_session(
                self.user_id,
                &self.client.device_id,
                self.target.file.file_id,
                self.target.media.id,
                domain::UnitKey::new(self.target.season, self.target.episode),
                &self.target.file.version,
                self.now,
            ) {
                Ok(id) => id,
                Err(store::StoreError::Protected(error) | store::StoreError::Missing(error)) => {
                    tracing::warn!(%error, user_id = %self.user_id, device_id = %self.client.device_id, "Jellyfin playback session issuance ignored");
                    return Ok(None);
                }
                Err(error) => return Err(error.to_string()),
            }
        } else {
            return Ok(None);
        };
        // All protocol events commit a real binding, including clients that omit PlaySessionId.
        let binding = store
            .play_session_binding(self.user_id, &self.client.device_id, &id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "issued Jellyfin Playback binding disappeared".to_string())?;
        Ok(Some((id, binding)))
    }

    fn reusable_session(
        &self,
        store: &Store,
        prior: Option<&SessionRow>,
    ) -> Result<Option<String>, String> {
        let Some(prior) = prior.filter(|session| same_target(session, self.target)) else {
            return Ok(None);
        };
        let Some(id) = &prior.play_session_id else {
            return Ok(None);
        };
        let binding = store
            .play_session_binding(self.user_id, &self.client.device_id, id)
            .map_err(|error| error.to_string())?;
        Ok(binding
            .filter(|binding| {
                binding.ledger_id == self.target.file.file_id
                    && binding.file_revision == Some(self.target.file.version.revision)
                    && binding.source_version.as_deref()
                        == Some(self.target.file.version.source_version.as_str())
                    && binding.state != store::PlaySessionIdState::Closed
            })
            .map(|_| id.clone()))
    }

    fn bound_event(
        &self,
        id: String,
        binding: store::PlaySessionBinding,
        position_ms: Option<i64>,
        paused: bool,
    ) -> Option<store::playback::BoundPlaybackEvent> {
        let (Some(revision), Some(source_version)) =
            (binding.file_revision, binding.source_version)
        else {
            return None;
        };
        let item = if self.target.season == UNIT_WHOLE {
            domain::TypedItemId::Work(self.target.media.id)
        } else {
            domain::TypedItemId::Unit {
                media: self.target.media.id,
                key: domain::UnitKey::new(self.target.season, self.target.episode),
            }
        };
        let event_type = match self.event {
            PlaybackEvent::Playing => store::playback::PlaybackEventType::Playing,
            PlaybackEvent::Progress => store::playback::PlaybackEventType::Progress,
            PlaybackEvent::Stopped => store::playback::PlaybackEventType::Stopped,
        };
        Some(store::playback::BoundPlaybackEvent {
            user_id: self.user_id,
            device_id: self.client.device_id.clone(),
            session_id: id,
            generation: binding.generation,
            event_sequence: self.identity.event_sequence,
            item,
            source_id: domain::PhysicalSourceId {
                file_id: binding.ledger_id,
                revision,
            },
            source_version,
            position_ms: position_ms.map(|value| value.max(0)),
            duration_ms: self.target.duration_ms,
            audio_track: None,
            subtitle_track: None,
            paused,
            playback_rate: 1.0,
            rate_bps: 0,
            client: self.client.client.clone(),
            device_name: self.client.device_name.clone(),
            client_version: self.client.client_version.clone(),
            play_method: Some("DirectPlay".into()),
            event_type,
        })
    }
}

fn same_target(session: &SessionRow, target: &PlaybackTarget) -> bool {
    session.media_id == target.media.id
        && session.ledger_id.as_deref() == Some(target.ledger_id.as_str())
        && session.season.unwrap_or(UNIT_WHOLE) == target.season
        && session.episode.unwrap_or(UNIT_WHOLE) == target.episode
}

fn classify_protocol_event(
    previous: Option<&SessionRow>,
    target: &PlaybackTarget,
    event: PlaybackEvent,
) -> crate::playback_events::EventDecision {
    use crate::playback_events::EventDecision;
    match event {
        PlaybackEvent::Playing => EventDecision::Start,
        PlaybackEvent::Progress if previous.is_some_and(|session| same_target(session, target)) => {
            EventDecision::Update
        }
        PlaybackEvent::Stopped if previous.is_some_and(|session| same_target(session, target)) => {
            EventDecision::Stop
        }
        _ => EventDecision::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use domain::{Media, MediaId, MediaKind, TypedItemId, UnitKey};
    use downloader::MemoryDownloader;
    use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};

    struct NoFetch;
    impl Fetcher for NoFetch {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("unused".into()))
        }
    }

    fn setup() -> (
        tempfile::TempDir,
        ApiServerProvider,
        Arc<crate::blocking_budget::BlockingBudget>,
        UserId,
        String,
        media_server::provider::MediaItemSnapshot,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let budget = Arc::new(crate::blocking_budget::BlockingBudget::new(1));
        let state = crate::management::ApiState::new(
            Store::open(dir.path().join("data")).unwrap(),
            "management-secret".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoFetch),
            Arc::new(MemoryDownloader::new(dir.path().join("stage"))),
        )
        .unwrap()
        .with_http_work(budget.clone());
        let user = state.store.admin_user_id().unwrap();
        let media = state
            .store
            .ensure_media(Media {
                id: MediaId::new(),
                kind: MediaKind::Tv,
                title: "Deadline".into(),
                year: None,
                original_title: None,
                aliases: vec![],
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
        let path = state
            .store
            .library_root(MediaKind::Tv)
            .unwrap()
            .join("S01E01.mkv");
        std::fs::write(&path, b"fixture-bytes").unwrap();
        let key = UnitKey::new(1, 1);
        store::test_support::publish_fixture_file_units(
            &state.store,
            &store::test_support::FixtureFile {
                media_id: media.id,
                path: path.display().to_string(),
                ..Default::default()
            },
            &[key],
        )
        .unwrap();
        let item_id = TypedItemId::Unit {
            media: media.id,
            key,
        }
        .to_wire_string();
        let snapshot = super::super::items::entry_snapshot(&state, user, &item_id)
            .unwrap()
            .unwrap();
        (
            dir,
            ApiServerProvider::new(state),
            budget,
            user,
            item_id,
            snapshot,
        )
    }

    #[test]
    fn reread_timeout_falls_back_and_releases_http_work_permit_at_deadline() {
        let (_dir, provider, budget, user, item_id, snapshot) = setup();
        let pool = provider.state.store.reader_pool(store::Db::Library);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let held: Vec<_> = std::iter::from_fn(|| pool.try_checkout().ok()).collect();
            assert!(!held.is_empty());
            assert_eq!(pool.available(), 0);
            let started = Instant::now();
            let result = resolve_single_item_until(
                &provider,
                user,
                &item_id,
                &snapshot,
                started + Duration::from_millis(120),
            )
            .await;
            let elapsed = started.elapsed();
            let permit_released = budget.reserve(Duration::from_millis(250)).await;
            drop(held);
            assert!(result.unwrap().is_none());
            assert!(
                elapsed < Duration::from_secs(2),
                "re-read exceeded deadline: {elapsed:?}"
            );
            permit_released.expect(
                "re-read blocking worker must release http_work permit at deadline instead of holding 5s STORE_READ_WAIT",
            );
        });
    }

    #[test]
    fn reread_skips_sql_when_deadline_already_elapsed() {
        let (_dir, provider, budget, user, item_id, snapshot) = setup();
        let pool = provider.state.store.reader_pool(store::Db::Library);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let held: Vec<_> = std::iter::from_fn(|| pool.try_checkout().ok()).collect();
            let started = Instant::now();
            let result =
                resolve_single_item_until(&provider, user, &item_id, &snapshot, started).await;
            let elapsed = started.elapsed();
            let permits_after = budget.available_permits();
            drop(held);
            assert!(result.unwrap().is_none());
            assert!(elapsed < Duration::from_millis(200));
            assert_eq!(permits_after, 1);
        });
    }

    #[test]
    fn reread_returns_refreshed_snapshot_when_version_matches_and_none_on_revision_change() {
        let (_dir, provider, _budget, user, item_id, snapshot) = setup();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(2);
            let same = resolve_single_item_until(&provider, user, &item_id, &snapshot, deadline)
                .await
                .unwrap();
            assert!(same.is_some());
            let mut stale = snapshot.clone();
            stale.file.version.revision += 1;
            let mismatch = resolve_single_item_until(&provider, user, &item_id, &stale, deadline)
                .await
                .unwrap();
            assert!(mismatch.is_none());
        });
    }
}
