//! `subscribe` and `catalog` host port implementations for WASM plugins.

use std::str::FromStr;

use domain::{Coverage, MediaKind, SubscribeId, UserRole};
use plugin_api::{
    ApiError, EpisodeAirInfo, ErrorCode, GuestRole, PageRequest, SubscribeDetail,
    SubscribeDetailPage,
};
use plugin_host::{EntityPage, EntityView, HostPorts, Invocation};
use store::plugins::{PluginGrant, PluginGrantScope, PluginSubject};

use super::{ActiveAuth, StoreHostPorts, api_err, map_store_error, parse_subscribe_scope_id, site};

fn has_read_subscribes_grant_for(grants: &[PluginGrant], sub_id: SubscribeId) -> bool {
    grants.iter().any(|g| {
        g.capability == "read:subscribes"
            && match &g.scope {
                PluginGrantScope::Global => true,
                PluginGrantScope::Object { kind, id } if kind.trim() == "subscribe" => {
                    parse_subscribe_scope_id(id) == Some(sub_id)
                }
                _ => false,
            }
    })
}

fn require_non_site_bound_runtime(
    ports: &StoreHostPorts,
    inv: &Invocation,
    port_name: &str,
    cap: &str,
) -> Result<(super::ActiveInvocation, Vec<PluginGrant>), ApiError> {
    if inv.role == GuestRole::Lifecycle {
        return Err(api_err(
            ErrorCode::WrongContext,
            &format!("{port_name} port is forbidden during lifecycle validation"),
        ));
    }
    let ctx = ports.lookup(inv)?;
    let ActiveAuth::Runtime {
        authority, grants, ..
    } = &ctx.auth
    else {
        return Err(api_err(
            ErrorCode::WrongContext,
            &format!("{port_name} port unavailable during lifecycle validation"),
        ));
    };
    if !ports.authorized(inv, cap) {
        return Err(api_err(
            ErrorCode::PermissionDenied,
            &format!("missing {cap} grant"),
        ));
    }
    ctx.deps
        .store
        .validate_plugin_state_authority(authority)
        .map_err(map_store_error)?;
    if authority.site_id().is_some() {
        return Err(api_err(
            ErrorCode::PermissionDenied,
            &format!("{port_name} port is forbidden for site-bound plugins"),
        ));
    }
    let grants = grants.clone();
    Ok((ctx, grants))
}

fn subject_owner_filter(ctx: &super::ActiveInvocation) -> Result<Option<domain::UserId>, ApiError> {
    match ctx.subject {
        PluginSubject::User(uid) => {
            let user = ctx
                .deps
                .store
                .get_user(uid)
                .map_err(map_store_error)?
                .ok_or_else(|| api_err(ErrorCode::PermissionDenied, "unknown user subject"))?;
            if user.role == UserRole::Admin {
                Ok(None)
            } else {
                Ok(Some(uid))
            }
        }
        PluginSubject::Task { .. } => Ok(None),
    }
}

pub(super) fn subscribe_list(
    ports: &StoreHostPorts,
    inv: &Invocation,
    page: PageRequest,
) -> Result<EntityPage, ApiError> {
    let (ctx, grants) = require_non_site_bound_runtime(ports, inv, "subscribe", "read:subscribes")?;
    let owner_filter = subject_owner_filter(&ctx)?;
    let mut subs = ctx
        .deps
        .store
        .list_all_subscribes()
        .map_err(map_store_error)?;
    subs.retain(|s| {
        has_read_subscribes_grant_for(&grants, s.id)
            && owner_filter.is_none_or(|uid| s.user_id == uid)
    });
    subs.sort_by_key(|s| s.id.to_string());
    let limit = (page.limit.max(1) as usize).min(100);
    let filtered: Vec<_> = subs
        .into_iter()
        .filter(|s| {
            page.cursor
                .as_deref()
                .is_none_or(|cursor| s.id.to_string().as_str() > cursor)
        })
        .take(limit + 1)
        .collect();
    let has_more = filtered.len() > limit;
    let items: Vec<EntityView> = filtered
        .into_iter()
        .take(limit)
        .map(|s| EntityView {
            handle: s.id.to_string(),
            revision: 1,
            observed_at: crate::job_loop::unix_now().max(0) as u64,
        })
        .collect();
    let next_cursor = if has_more {
        items.last().map(|item| item.handle.clone())
    } else {
        None
    };
    Ok(EntityPage { items, next_cursor })
}

pub(super) fn subscribe_get(
    ports: &StoreHostPorts,
    inv: &Invocation,
    handle: &str,
) -> Result<EntityView, ApiError> {
    let (ctx, grants) = require_non_site_bound_runtime(ports, inv, "subscribe", "read:subscribes")?;
    let sub_id = SubscribeId::from_str(site::strip_kind_prefix(handle, "subscribe"))
        .map_err(|_| api_err(ErrorCode::InvalidArgument, "invalid subscribe handle"))?;
    if !has_read_subscribes_grant_for(&grants, sub_id) {
        return Err(api_err(
            ErrorCode::PermissionDenied,
            "missing read:subscribes grant for subscribe",
        ));
    }
    let owner_filter = subject_owner_filter(&ctx)?;
    let sub = ctx
        .deps
        .store
        .get_subscribe(sub_id)
        .map_err(map_store_error)?
        .ok_or_else(|| api_err(ErrorCode::NotFound, "subscribe not found"))?;
    if owner_filter.is_some_and(|uid| sub.user_id != uid) {
        return Err(api_err(
            ErrorCode::PermissionDenied,
            "subscribe belongs to another user",
        ));
    }
    Ok(EntityView {
        handle: sub.id.to_string(),
        revision: 1,
        observed_at: crate::job_loop::unix_now().max(0) as u64,
    })
}

pub(super) fn subscribe_list_details(
    ports: &StoreHostPorts,
    inv: &Invocation,
    page: PageRequest,
) -> Result<SubscribeDetailPage, ApiError> {
    let (ctx, grants) = require_non_site_bound_runtime(ports, inv, "subscribe", "read:subscribes")?;
    let owner_filter = subject_owner_filter(&ctx)?;
    let mut subs = ctx
        .deps
        .store
        .list_all_subscribes()
        .map_err(map_store_error)?;
    subs.retain(|s| {
        has_read_subscribes_grant_for(&grants, s.id)
            && owner_filter.is_none_or(|uid| s.user_id == uid)
    });
    subs.sort_by_key(|s| s.id.to_string());
    let limit = (page.limit.max(1) as usize).min(100);
    let filtered: Vec<_> = subs
        .into_iter()
        .filter(|s| {
            page.cursor
                .as_deref()
                .is_none_or(|cursor| s.id.to_string().as_str() > cursor)
        })
        .take(limit + 1)
        .collect();
    let has_more = filtered.len() > limit;
    let page_subs: Vec<_> = filtered.into_iter().take(limit).collect();

    let mut items = Vec::with_capacity(page_subs.len());
    for sub in page_subs {
        let media = ctx
            .deps
            .store
            .get_media(sub.media_id)
            .map_err(map_store_error)?;
        let (title, kind, year, tmdb_id, douban_id) = match media {
            Some(m) => (
                m.title,
                match m.kind {
                    MediaKind::Movie => "movie",
                    MediaKind::Tv => "tv",
                    MediaKind::Video => "video",
                }
                .to_string(),
                m.year.map(u32::from),
                m.tmdb_id,
                m.douban_id,
            ),
            None => (
                String::new(),
                match sub.coverage {
                    Coverage::Movie => "movie",
                    Coverage::Tv { .. } => "tv",
                }
                .to_string(),
                None,
                None,
                None,
            ),
        };
        let (season, episode_from, episode_to) = match sub.coverage {
            Coverage::Movie => (None, None, None),
            Coverage::Tv {
                season,
                episode_from,
                episode_to,
            } => (Some(season), Some(episode_from), episode_to),
        };
        items.push(SubscribeDetail {
            handle: sub.id.to_string(),
            id: sub.id.to_string(),
            media_id: sub.media_id.to_string(),
            title,
            kind,
            year,
            tmdb_id,
            douban_id,
            season,
            episode_from,
            episode_to,
            tracking_state: sub.tracking_state,
            revision: 1,
        });
    }
    let next_cursor = if has_more {
        items.last().map(|item| item.id.clone())
    } else {
        None
    };
    Ok(SubscribeDetailPage { items, next_cursor })
}

pub(super) fn catalog_season_episodes(
    ports: &StoreHostPorts,
    inv: &Invocation,
    tmdb_id: &str,
    season: u32,
) -> Result<Vec<EpisodeAirInfo>, ApiError> {
    let (ctx, _) = require_non_site_bound_runtime(ports, inv, "catalog", "read:catalog")?;
    let trimmed = tmdb_id.trim();
    if trimmed.is_empty() {
        return Err(api_err(
            ErrorCode::InvalidArgument,
            "tmdb_id must not be empty",
        ));
    }
    if season == 0 {
        return Err(api_err(
            ErrorCode::InvalidArgument,
            "season must be greater than zero",
        ));
    }
    match ctx.deps.catalog.season_details(trimmed, season) {
        Ok(eps) if !eps.is_empty() => {
            return Ok(eps
                .into_iter()
                .map(|ep| EpisodeAirInfo {
                    episode_number: ep.episode_number,
                    air_date: ep.air_date,
                    name: ep.name,
                })
                .collect());
        }
        Ok(_) => {}
        Err(live_err) => {
            if let Ok(Some(cached)) = ctx.deps.catalog.cached_season_episodes(trimmed, season)
                && !cached.is_empty()
            {
                tracing::warn!(
                    tmdb_id = %trimmed,
                    season,
                    error = %live_err,
                    "season_details failed; falling back to cached season episodes"
                );
                return Ok(cached
                    .into_iter()
                    .map(|ep| EpisodeAirInfo {
                        episode_number: ep.episode_number,
                        air_date: ep.air_date,
                        name: None,
                    })
                    .collect());
            }
            return Err(api_err(ErrorCode::Upstream, &live_err));
        }
    }
    let cached = ctx
        .deps
        .catalog
        .cached_season_episodes(trimmed, season)
        .map_err(|e| api_err(ErrorCode::Upstream, &e))?;
    Ok(cached
        .unwrap_or_default()
        .into_iter()
        .map(|ep| EpisodeAirInfo {
            episode_number: ep.episode_number,
            air_date: ep.air_date,
            name: None,
        })
        .collect())
}

pub(super) fn catalog_movie_release(
    ports: &StoreHostPorts,
    inv: &Invocation,
    tmdb_id: &str,
) -> Result<Option<String>, ApiError> {
    let (ctx, _) = require_non_site_bound_runtime(ports, inv, "catalog", "read:catalog")?;
    let trimmed = tmdb_id.trim();
    if trimmed.is_empty() {
        return Err(api_err(
            ErrorCode::InvalidArgument,
            "tmdb_id must not be empty",
        ));
    }
    let meta = ctx
        .deps
        .catalog
        .metadata(MediaKind::Movie, trimmed)
        .map_err(|e| api_err(ErrorCode::Upstream, &e))?;
    Ok(meta.and_then(|m| m.release_date))
}
