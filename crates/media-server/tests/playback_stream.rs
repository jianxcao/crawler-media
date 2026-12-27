#[path = "support/mod.rs"]
mod support;
use support::fixture_provider;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use domain::UserId;
use media_server::provider::{
    AuthenticateError, MediaItemSnapshot, MediaServerProvider, PlaybackClientInfo, PlaybackEvent,
    PlaybackEventIdentity, ServerLibrary, ServerUser,
};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

struct DirectStreamProvider {
    user_id: UserId,
    strm_path: PathBuf,
}

#[async_trait::async_trait]
impl MediaServerProvider for DirectStreamProvider {
    async fn resumable_items_page(
        &self,
        user_id: domain::UserId,
        parent_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::resume_items(self, user_id, parent_id, offset, limit).await
    }

    async fn next_up_items(
        &self,
        user_id: domain::UserId,
        series_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::next_up_items(self, user_id, series_id, offset, limit).await
    }
    async fn query_latest_items(
        &self,
        _principal: media_server::provider::QueryPrincipal,
        _query: media_server::provider::ServerItemQuery,
    ) -> Result<Vec<MediaItemSnapshot>, media_server::provider::QueryError> {
        Ok(Vec::new())
    }

    async fn query_visible_items(
        &self,
        principal: media_server::provider::QueryPrincipal,
        query: media_server::provider::ServerItemQuery,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::select_items(self, principal.user_id, query)
            .await
            .map_err(Into::into)
    }

    async fn issue_play_session(
        &self,
        _user_id: UserId,
        _device_id: &str,
        _snapshot: &media_server::provider::MediaItemSnapshot,
    ) -> Result<String, String> {
        Ok(uuid::Uuid::new_v4().to_string())
    }
    fn server_id(&self) -> String {
        "test-server".into()
    }

    async fn authenticate_password(
        &self,
        _username: &str,
        _password: &str,
    ) -> Result<Option<(String, ServerUser)>, AuthenticateError> {
        Ok(None)
    }

    async fn user_id_by_token(
        &self,
        token: &str,
        _deadline: Option<std::time::Instant>,
    ) -> Result<Option<UserId>, media_server::provider::QueryError> {
        Ok((token == "play-token").then_some(self.user_id))
    }
    async fn revoke_token(&self, _token: &str) -> Result<(), media_server::provider::QueryError> {
        Ok(())
    }

    async fn get_user_for_query(
        &self,
        principal: media_server::provider::QueryPrincipal,
    ) -> Result<Option<ServerUser>, media_server::provider::QueryError> {
        self.get_user(principal.user_id)
            .await
            .map_err(media_server::provider::QueryError::Internal)
    }
    async fn list_visible_libraries_for_query(
        &self,
        principal: media_server::provider::QueryPrincipal,
    ) -> Result<Vec<ServerLibrary>, media_server::provider::QueryError> {
        self.list_visible_libraries(principal.user_id)
            .await
            .map_err(media_server::provider::QueryError::Internal)
    }
    async fn get_user(&self, user_id: UserId) -> Result<Option<ServerUser>, String> {
        Ok((user_id == self.user_id).then(|| ServerUser {
            id: self.user_id,
            login: "viewer".into(),
            is_admin: false,
        }))
    }

    async fn list_visible_libraries(&self, _user_id: UserId) -> Result<Vec<ServerLibrary>, String> {
        Ok(Vec::new())
    }

    async fn list_visible_items(
        &self,
        _user_id: UserId,
        _parent_id: Option<&str>,
    ) -> Result<Vec<MediaItemSnapshot>, String> {
        Ok(Vec::new())
    }

    async fn resolve_single_item(
        &self,
        _user_id: UserId,
        _id: &str,
    ) -> Result<Option<MediaItemSnapshot>, String> {
        Ok(None)
    }

    async fn resolve_cover_bytes(
        &self,
        _user_id: Option<UserId>,
        _id: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }

    async fn resolve_poster_bytes(
        &self,
        _user_id: Option<UserId>,
        _id: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }

    async fn resolve_stream_source(
        &self,
        _user_id: UserId,
        id: &str,
    ) -> Result<Option<(PathBuf, bool)>, String> {
        Ok((id == "episode").then(|| (self.strm_path.clone(), true)))
    }

    async fn set_user_marks(
        &self,
        _user_id: UserId,
        _id: &str,
        _played: Option<bool>,
        _favorite: Option<bool>,
    ) -> Result<bool, media_server::provider::UserMarksError> {
        Ok(true)
    }

    async fn report_playback_event(
        &self,
        _user_id: UserId,
        _id: &str,
        _position_ms: Option<i64>,
        _paused: bool,
        _client: PlaybackClientInfo,
        _event: PlaybackEvent,
        _identity: PlaybackEventIdentity,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn is_device_revoked(&self, _user_id: UserId, device_id: &str) -> Result<bool, String> {
        Ok(device_id == "banned-device")
    }
}

#[tokio::test]
async fn strm_playback_redirects_directly_to_the_source_url() {
    let tmp = tempfile::tempdir().unwrap();
    let strm_path = tmp.path().join("episode.strm");
    std::fs::write(&strm_path, "https://cdn.example/episode.mkv?token=secret\n").unwrap();
    let provider = Arc::new(DirectStreamProvider {
        user_id: UserId::new(),
        strm_path,
    });
    let app = media_server::media_routes(provider);
    for prefix in ["", "/emby"] {
        for path in ["Videos", "videos"] {
            for suffix in ["stream", "stream.mkv"] {
                let request = Request::get(format!("{prefix}/{path}/episode/{suffix}"))
                    .header("authorization", "Bearer play-token")
                    .body(Body::empty())
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();

                assert_eq!(response.status(), StatusCode::FOUND);
                assert_eq!(
                    response.headers().get("location").unwrap(),
                    "https://cdn.example/episode.mkv?token=secret"
                );
            }
        }
    }
}

#[tokio::test]
async fn revoked_device_stream_request_is_forbidden() {
    let tmp = tempfile::tempdir().unwrap();
    let strm_path = tmp.path().join("episode.strm");
    std::fs::write(&strm_path, "https://cdn.example/episode.mkv\n").unwrap();
    let provider = Arc::new(DirectStreamProvider {
        user_id: UserId::new(),
        strm_path,
    });
    let app = media_server::media_routes(provider);
    for prefix in ["", "/emby"] {
        for path in ["Videos", "videos"] {
            for suffix in ["stream", "stream.mkv"] {
                let request = Request::get(format!(
                    "{prefix}/{path}/episode/{suffix}?DeviceId=banned-device"
                ))
                .header("authorization", "Bearer play-token")
                .body(Body::empty())
                .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                assert!(response.headers().get("location").is_none());
            }
        }
    }
}

#[tokio::test]
async fn selected_version_is_the_streamed_version() {
    let tmp = tempfile::tempdir().unwrap();
    let file_a_path = tmp.path().join("movie_a.mkv");
    let file_b_path = tmp.path().join("movie_b.mkv");
    std::fs::write(&file_a_path, b"AAAA_movie_content_extra").unwrap();
    std::fs::write(&file_b_path, b"BBBB_movie_content_extra").unwrap();

    let provider = Arc::new(MultiVersionStreamProvider {
        user_id: UserId::new(),
        file_a_path,
        file_b_path,
    });
    let app = media_server::media_routes(provider);

    // Request stream for file B specifically via MediaSourceId / file_id
    let request = Request::get("/Videos/movie_item/stream?MediaSourceId=file_b")
        .header("authorization", "Bearer play-token")
        .header("range", "bytes=0-3")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    // Range bytes must equal the first four bytes of selected source B ("BBBB")
    assert_eq!(&bytes[..], b"BBBB");
}

struct MultiVersionStreamProvider {
    user_id: UserId,
    file_a_path: PathBuf,
    file_b_path: PathBuf,
}

#[async_trait::async_trait]
impl MediaServerProvider for MultiVersionStreamProvider {
    async fn resumable_items_page(
        &self,
        user_id: domain::UserId,
        parent_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::resume_items(self, user_id, parent_id, offset, limit).await
    }

    async fn next_up_items(
        &self,
        user_id: domain::UserId,
        series_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::next_up_items(self, user_id, series_id, offset, limit).await
    }
    async fn query_latest_items(
        &self,
        _principal: media_server::provider::QueryPrincipal,
        _query: media_server::provider::ServerItemQuery,
    ) -> Result<Vec<MediaItemSnapshot>, media_server::provider::QueryError> {
        Ok(Vec::new())
    }

    async fn query_visible_items(
        &self,
        principal: media_server::provider::QueryPrincipal,
        query: media_server::provider::ServerItemQuery,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::select_items(self, principal.user_id, query)
            .await
            .map_err(Into::into)
    }

    fn server_id(&self) -> String {
        "test-multi-version".into()
    }
    async fn authenticate_password(
        &self,
        _username: &str,
        _password: &str,
    ) -> Result<Option<(String, ServerUser)>, AuthenticateError> {
        Ok(None)
    }
    async fn resolve_cover_bytes(
        &self,
        _user_id: Option<UserId>,
        _id: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
    async fn resolve_poster_bytes(
        &self,
        _user_id: Option<UserId>,
        _id: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
    async fn user_id_by_token(
        &self,
        token: &str,
        _deadline: Option<std::time::Instant>,
    ) -> Result<Option<UserId>, media_server::provider::QueryError> {
        Ok((token == "play-token").then_some(self.user_id))
    }
    async fn revoke_token(&self, _token: &str) -> Result<(), media_server::provider::QueryError> {
        Ok(())
    }
    async fn get_user_for_query(
        &self,
        principal: media_server::provider::QueryPrincipal,
    ) -> Result<Option<ServerUser>, media_server::provider::QueryError> {
        self.get_user(principal.user_id)
            .await
            .map_err(media_server::provider::QueryError::Internal)
    }
    async fn list_visible_libraries_for_query(
        &self,
        principal: media_server::provider::QueryPrincipal,
    ) -> Result<Vec<ServerLibrary>, media_server::provider::QueryError> {
        self.list_visible_libraries(principal.user_id)
            .await
            .map_err(media_server::provider::QueryError::Internal)
    }
    async fn get_user(&self, user_id: UserId) -> Result<Option<ServerUser>, String> {
        Ok((user_id == self.user_id).then(|| ServerUser {
            id: self.user_id,
            login: "viewer".into(),
            is_admin: false,
        }))
    }
    async fn list_visible_libraries(&self, _user_id: UserId) -> Result<Vec<ServerLibrary>, String> {
        Ok(Vec::new())
    }
    async fn list_visible_items(
        &self,
        _user_id: UserId,
        _parent_id: Option<&str>,
    ) -> Result<Vec<MediaItemSnapshot>, String> {
        Ok(Vec::new())
    }
    async fn resolve_single_item(
        &self,
        _user_id: UserId,
        _id: &str,
    ) -> Result<Option<MediaItemSnapshot>, String> {
        Ok(None)
    }
    async fn resolve_stream_source(
        &self,
        _user_id: UserId,
        _id: &str,
    ) -> Result<Option<(PathBuf, bool)>, String> {
        Ok(Some((self.file_a_path.clone(), false)))
    }
    async fn resolve_stream_source_bound(
        &self,
        _user_id: UserId,
        _id: &str,
        media_source_id: Option<&str>,
        _play_session_id: Option<&str>,
        _device_id: Option<&str>,
    ) -> Result<Option<(PathBuf, bool)>, String> {
        if media_source_id == Some("file_b") {
            Ok(Some((self.file_b_path.clone(), false)))
        } else {
            Ok(Some((self.file_a_path.clone(), false)))
        }
    }
    async fn set_user_marks(
        &self,
        _user_id: UserId,
        _id: &str,
        _played: Option<bool>,
        _favorite: Option<bool>,
    ) -> Result<bool, media_server::provider::UserMarksError> {
        Ok(true)
    }
    async fn report_playback_event(
        &self,
        _user_id: UserId,
        _id: &str,
        _position_ms: Option<i64>,
        _paused: bool,
        _client: PlaybackClientInfo,
        _event: PlaybackEvent,
        _identity: PlaybackEventIdentity,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn is_device_revoked(&self, _user_id: UserId, _device_id: &str) -> Result<bool, String> {
        Ok(false)
    }
    async fn issue_play_session(
        &self,
        _user_id: UserId,
        _device_id: &str,
        _snapshot: &media_server::provider::MediaItemSnapshot,
    ) -> Result<String, String> {
        Ok(uuid::Uuid::new_v4().to_string())
    }
}

struct VerifiedHandleProvider {
    user_id: UserId,
    orig_path: PathBuf,
    on_play_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    is_strm: bool,
}

#[async_trait::async_trait]
impl MediaServerProvider for VerifiedHandleProvider {
    fn server_id(&self) -> String {
        "srv-fd".into()
    }
    async fn authenticate_password(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<(String, ServerUser)>, AuthenticateError> {
        Ok(None)
    }
    async fn user_id_by_token(
        &self,
        token: &str,
        _: Option<std::time::Instant>,
    ) -> Result<Option<UserId>, media_server::provider::QueryError> {
        Ok((token == "tok-fd").then_some(self.user_id))
    }
    async fn revoke_token(&self, _: &str) -> Result<(), media_server::provider::QueryError> {
        Ok(())
    }
    async fn get_user_for_query(
        &self,
        principal: media_server::provider::QueryPrincipal,
    ) -> Result<Option<ServerUser>, media_server::provider::QueryError> {
        self.get_user(principal.user_id)
            .await
            .map_err(media_server::provider::QueryError::Internal)
    }
    async fn list_visible_libraries_for_query(
        &self,
        principal: media_server::provider::QueryPrincipal,
    ) -> Result<Vec<ServerLibrary>, media_server::provider::QueryError> {
        self.list_visible_libraries(principal.user_id)
            .await
            .map_err(media_server::provider::QueryError::Internal)
    }
    async fn get_user(&self, user_id: UserId) -> Result<Option<ServerUser>, String> {
        Ok((user_id == self.user_id).then(|| ServerUser {
            id: self.user_id,
            login: "fd".into(),
            is_admin: true,
        }))
    }
    async fn list_visible_libraries(&self, _: UserId) -> Result<Vec<ServerLibrary>, String> {
        Ok(Vec::new())
    }
    async fn list_visible_items(
        &self,
        _: UserId,
        _: Option<&str>,
    ) -> Result<Vec<MediaItemSnapshot>, String> {
        Ok(Vec::new())
    }
    async fn query_visible_items(
        &self,
        principal: media_server::provider::QueryPrincipal,
        query: media_server::provider::ServerItemQuery,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::select_items(self, principal.user_id, query)
            .await
            .map_err(Into::into)
    }
    async fn query_latest_items(
        &self,
        _: media_server::provider::QueryPrincipal,
        _: media_server::provider::ServerItemQuery,
    ) -> Result<Vec<MediaItemSnapshot>, media_server::provider::QueryError> {
        Ok(Vec::new())
    }
    async fn next_up_items(
        &self,
        user_id: UserId,
        series_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::next_up_items(self, user_id, series_id, offset, limit).await
    }
    async fn resumable_items_page(
        &self,
        user_id: UserId,
        parent_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<media_server::provider::ServerItemPage, media_server::provider::QueryError> {
        fixture_provider::resume_items(self, user_id, parent_id, offset, limit).await
    }
    async fn resolve_cover_bytes(
        &self,
        _: Option<UserId>,
        _: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
    async fn resolve_poster_bytes(
        &self,
        _: Option<UserId>,
        _: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
    async fn resolve_single_item(
        &self,
        _: UserId,
        _: &str,
    ) -> Result<Option<MediaItemSnapshot>, String> {
        Ok(None)
    }
    async fn resolve_stream_source(
        &self,
        _: UserId,
        _: &str,
    ) -> Result<Option<(PathBuf, bool)>, String> {
        Ok(Some((self.orig_path.clone(), self.is_strm)))
    }
    async fn prepare_video_stream(
        &self,
        _: UserId,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<Option<media_server::provider::ResolvedVideoStream>, String> {
        let verified_local = if self.is_strm {
            None
        } else {
            let f = std::fs::File::open(&self.orig_path).unwrap();
            let swap = self.orig_path.with_extension("swap");
            std::fs::write(&swap, b"WWWWWWWWWW").unwrap();
            std::fs::rename(&swap, &self.orig_path).unwrap();
            Some(f)
        };
        let count = self.on_play_count.clone();
        Ok(Some(media_server::provider::ResolvedVideoStream {
            path: self.orig_path.clone(),
            is_strm: self.is_strm,
            verified_local,
            on_playback: Some(Box::new(move || {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })),
        }))
    }
    async fn set_user_marks(
        &self,
        _: UserId,
        _: &str,
        _: Option<bool>,
        _: Option<bool>,
    ) -> Result<bool, media_server::provider::UserMarksError> {
        Ok(true)
    }
    async fn report_playback_event(
        &self,
        _: UserId,
        _: &str,
        _: Option<i64>,
        _: bool,
        _: PlaybackClientInfo,
        _: PlaybackEvent,
        _: PlaybackEventIdentity,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn issue_play_session(
        &self,
        _: UserId,
        _: &str,
        _: &media_server::provider::MediaItemSnapshot,
    ) -> Result<String, String> {
        Ok(uuid::Uuid::new_v4().to_string())
    }
}

#[tokio::test]
async fn verified_local_handle_survives_path_swap_and_honors_method_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("movie.mkv");
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = media_server::media_routes(Arc::new(VerifiedHandleProvider {
        user_id: UserId::new(),
        orig_path: path.clone(),
        on_play_count: count.clone(),
        is_strm: false,
    }));

    // GET Range reads original fd bytes and fires on_playback once.
    std::fs::write(&path, b"0123456789").unwrap();
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/Videos/item-1/stream")
                .header("authorization", "Bearer tok-fd")
                .header("Range", "bytes=1-3")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        axum::body::to_bytes(r.into_body(), 64)
            .await
            .unwrap()
            .as_ref(),
        b"123"
    );
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);

    // HEAD does not fire on_playback.
    std::fs::write(&path, b"0123456789").unwrap();
    let head = app
        .clone()
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/Videos/item-1/stream")
                .header("authorization", "Bearer tok-fd")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);

    // 416 does not fire on_playback.
    std::fs::write(&path, b"0123456789").unwrap();
    let bad = app
        .oneshot(
            Request::builder()
                .uri("/Videos/item-1/stream")
                .header("authorization", "Bearer tok-fd")
                .header("Range", "bytes=999-1000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);

    // STRM 302 redirect still works unchanged.
    let strm_path = dir.path().join("cloud.strm");
    std::fs::write(&strm_path, "https://example.invalid/strm\n").unwrap();
    let strm_app = media_server::media_routes(Arc::new(VerifiedHandleProvider {
        user_id: UserId::new(),
        orig_path: strm_path,
        on_play_count: count.clone(),
        is_strm: true,
    }));
    let redir = strm_app
        .oneshot(
            Request::builder()
                .uri("/Videos/item-2/stream")
                .header("authorization", "Bearer tok-fd")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(redir.status(), StatusCode::FOUND);
    assert_eq!(
        redir.headers().get("location").unwrap().to_str().unwrap(),
        "https://example.invalid/strm"
    );
}
