use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::broadcast;

use crate::auth::authenticate;
use crate::provider::{MediaServerProvider, QueryTiming};

mod catalog;
mod media;
mod parent_scope;
mod people;
mod sessions;
mod shows;
mod system;
mod user_data;
mod users;
mod websocket;

use catalog::{
    genre_by_name, genres, item_by_id, items, latest_items, resume_items, search_hints,
    studio_by_name, studios,
};
use media::playback_info;
use sessions::{session_playing, session_progress, session_stopped};
use shows::{show_episodes, show_seasons, shows_next_up};
use system::{
    authenticate_by_name, device_description, ping, public_system_info, quickconnect_enabled,
    sessions_capabilities, system_endpoint, system_info, users_logout,
};
use user_data::{mark_favorite, mark_played, unmark_favorite, unmark_played};
use users::{
    display_preferences, item_counts, media_folders, update_display_preferences, user_profile,
    user_views, virtual_folders,
};

pub use system::AuthBody;

#[derive(Clone)]
pub struct AppState {
    pub provider: Arc<dyn MediaServerProvider>,
    data_changes: broadcast::Sender<(domain::UserId, Value)>,
}

impl AppState {
    pub(super) fn new(provider: Arc<dyn MediaServerProvider>) -> Self {
        let (data_changes, _) = broadcast::channel(128);
        Self {
            provider,
            data_changes,
        }
    }
}
#[derive(Default, Deserialize)]
pub struct ItemsQuery {
    #[serde(default, rename = "ParentId", alias = "parentId")]
    pub parent_id: Option<String>,
    #[serde(default, rename = "StartIndex", alias = "startIndex")]
    pub start_index: Option<usize>,
    #[serde(default, rename = "Limit", alias = "limit")]
    pub limit: Option<usize>,
    #[serde(default, rename = "SeriesId", alias = "seriesId")]
    pub series_id: Option<String>,
    #[serde(default, rename = "SeasonId", alias = "seasonId")]
    pub season_id: Option<String>,
    #[serde(
        default,
        rename = "PersonIds",
        alias = "personIds",
        alias = "PersonId",
        alias = "personId"
    )]
    pub person_ids: Option<String>,
    #[serde(default, rename = "Filters", alias = "filters")]
    pub filters: Option<String>,
    #[serde(default, rename = "IsFavorite", alias = "isFavorite")]
    pub is_favorite: Option<bool>,
    #[serde(default, rename = "IsPlayed", alias = "isPlayed")]
    pub is_played: Option<bool>,
    #[serde(default, rename = "SortBy", alias = "sortBy")]
    pub sort_by: Option<String>,
    #[serde(default, rename = "SortOrder", alias = "sortOrder")]
    pub sort_order: Option<String>,
    #[serde(default, rename = "IncludeItemTypes", alias = "includeItemTypes")]
    pub include_item_types: Option<String>,
    #[serde(default, rename = "Recursive", alias = "recursive")]
    pub recursive: Option<bool>,
    #[serde(default, rename = "IsFolder", alias = "isFolder")]
    pub is_folder: Option<bool>,
    #[serde(default, rename = "SearchTerm", alias = "searchTerm")]
    pub search_term: Option<String>,
    #[serde(default, rename = "NameStartsWith", alias = "nameStartsWith")]
    pub name_starts_with: Option<String>,
    #[serde(
        default,
        rename = "Genres",
        alias = "genres",
        alias = "Genre",
        alias = "genre"
    )]
    pub genres: Option<String>,
    #[serde(
        default,
        rename = "GenreIds",
        alias = "genreIds",
        alias = "GenreId",
        alias = "genreId"
    )]
    pub genre_ids: Option<String>,
    #[serde(
        default,
        rename = "StudioIds",
        alias = "studioIds",
        alias = "Studios",
        alias = "studios"
    )]
    pub studio_ids: Option<String>,
    #[serde(default, rename = "Fields", alias = "fields")]
    pub fields: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct UserPath {
    #[serde(default)]
    pub(super) user_id: Option<String>,
}
#[derive(Deserialize)]
struct UserItemPath {
    user_id: Option<String>,
    id: String,
}
async fn item_id_for_user(
    provider: &dyn MediaServerProvider,
    path: UserItemPath,
    user_id: domain::UserId,
) -> Result<String, StatusCode> {
    parent_scope::require_user_path(provider, user_id, path.user_id.as_deref(), None).await?;
    Ok(path.id)
}
async fn playback_info_method_not_allowed() -> (
    StatusCode,
    [(axum::http::header::HeaderName, &'static str); 1],
) {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::ALLOW, "GET, POST")],
    )
}
pub fn routes(provider: Arc<dyn MediaServerProvider>) -> Router {
    let state = AppState::new(provider.clone());

    let protected = Router::new()
        .route("/UserViews", get(user_views))
        .route("/Users/{user_id}/Views", get(user_views))
        .route("/Library/MediaFolders", get(media_folders))
        .route("/Library/VirtualFolders", get(virtual_folders))
        .route("/Users/{user_id}", get(user_profile))
        .route("/Users/Me", get(user_profile))
        .route("/Items/Counts", get(item_counts))
        .route("/Users/{user_id}/Items/Counts", get(item_counts))
        .route("/Items", get(items))
        .route("/socket", get(websocket::connect))
        .route("/Persons/{name}", get(people::person_by_name))
        .route("/Genres", get(genres))
        .route("/Genres/{name}", get(genre_by_name))
        .route("/Studios", get(studios))
        .route("/Studios/{name}", get(studio_by_name))
        .route("/Search/Hints", get(search_hints))
        .route("/Users/{user_id}/Items", get(items))
        .route("/Users/{user_id}/Items/Resume", get(resume_items))
        .route("/Users/{user_id}/Items/Latest", get(latest_items))
        .route("/Shows/NextUp", get(shows_next_up))
        .route("/Shows/{id}/Seasons", get(show_seasons))
        .route("/Shows/{id}/Episodes", get(show_episodes))
        .route("/Items/{id}", get(item_by_id))
        .route("/Users/{user_id}/Items/{id}", get(item_by_id))
        .route(
            "/Users/{user_id}/FavoriteItems/{id}",
            post(mark_favorite).delete(unmark_favorite),
        )
        .route(
            "/Users/{user_id}/FavoriteItems/{id}/Delete",
            post(unmark_favorite),
        )
        .route(
            "/UserFavoriteItems/{id}",
            post(mark_favorite).delete(unmark_favorite),
        )
        .route(
            "/Users/{user_id}/PlayedItems/{id}",
            post(mark_played).delete(unmark_played),
        )
        .route(
            "/Users/{user_id}/PlayedItems/{id}/Delete",
            post(unmark_played),
        )
        .route(
            "/UserPlayedItems/{id}",
            post(mark_played).delete(unmark_played),
        )
        .route(
            "/Items/{id}/PlaybackInfo",
            get(playback_info)
                .post(playback_info)
                .head(playback_info_method_not_allowed)
                .fallback(playback_info_method_not_allowed),
        )
        .route("/System/Info", get(system_info))
        .route("/System/Endpoint", get(system_endpoint))
        .route("/QuickConnect/Enabled", get(quickconnect_enabled))
        .route(
            "/DisplayPreferences/{id}",
            get(display_preferences).post(update_display_preferences),
        )
        .route("/Sessions/Capabilities", post(sessions_capabilities))
        .route("/Sessions/Capabilities/Full", post(sessions_capabilities))
        .route("/Sessions/Playing", post(session_playing))
        .route("/Sessions/Playing/Progress", post(session_progress))
        .route("/Sessions/Playing/Stopped", post(session_stopped))
        .route("/Users/Logout", post(users_logout))
        .route("/Sessions/Logout", post(users_logout))
        .route_layer(axum::middleware::from_fn(move |req, next| {
            let p = provider.clone();
            authenticate(p, req, next)
        }))
        .route_layer(axum::middleware::from_fn(query_timing))
        .with_state(state.clone());

    let public = Router::new()
        .route("/Users/AuthenticateByName", post(authenticate_by_name))
        .route("/System/Info/Public", get(public_system_info))
        .route("/System/Ping", get(ping).post(ping))
        .route("/jellyfin", get(device_description))
        .with_state(state);

    let root = Router::new().merge(public).merge(protected);
    Router::new().merge(root.clone()).nest("/emby", root)
}

async fn query_timing(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path();
    let path = path.strip_prefix("/emby").unwrap_or(path);
    let covered = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && (path == "/Items"
        || (path.starts_with("/Users/")
            && (path.ends_with("/Items") || path.ends_with("/Items/Latest")))
        || (path.starts_with("/Shows/") && path.ends_with("/Episodes")));
    if covered && request.extensions().get::<QueryTiming>().is_none() {
        let timing = request
            .extensions_mut()
            .remove::<crate::provider::QueryTimingSeed>()
            .map(|seed| seed.0)
            .unwrap_or_else(QueryTiming::start);
        request.extensions_mut().insert(timing);
    }
    crate::query_metrics::observe_request(request, next).await
}

pub fn media_routes(provider: Arc<dyn MediaServerProvider>) -> Router {
    media::routes(provider)
}

// Handlers

impl ItemsQuery {
    /// Returns true when the Jellyfin `Fields` query parameter asks for `MediaSources`.
    pub(super) fn wants_media_sources(&self) -> bool {
        self.fields.as_deref().is_some_and(|raw| {
            raw.split(',')
                .any(|field| field.trim().eq_ignore_ascii_case("MediaSources"))
        })
    }

    /// 协议字段 → provider 的 typed 查询。默认值与 clamp 留在路由这一层：
    /// `Recursive` 缺省 true，`Limit` 缺省 100 并 clamp 到 1..=200。
    pub(crate) fn to_server_query(&self) -> crate::provider::ServerItemQuery {
        crate::provider::ServerItemQuery {
            parent_id: self.parent_id.clone(),
            series_id: self.series_id.clone(),
            season_id: self.season_id.clone(),
            person_ids: self.person_ids.clone(),
            filters: self.filters.clone(),
            is_favorite: self.is_favorite,
            is_played: self.is_played,
            sort_by: self.sort_by.clone(),
            sort_order: self.sort_order.clone(),
            include_item_types: self.include_item_types.clone(),
            recursive: self.recursive.unwrap_or(true),
            is_folder: self.is_folder,
            search_term: self.search_term.clone(),
            name_starts_with: self.name_starts_with.clone(),
            genres: self.genres.clone(),
            genre_ids: self.genre_ids.clone(),
            studio_ids: self.studio_ids.clone(),
            offset: self.start_index.unwrap_or(0),
            limit: self.limit.unwrap_or(100).clamp(1, 200),
        }
    }
}
