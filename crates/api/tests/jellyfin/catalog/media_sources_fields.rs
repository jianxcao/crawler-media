//! catalog 大类：列表 MediaSources（Episodes/NextUp/Resume 及 Fields=MediaSources）、
//! BaseItemDto 媒体元信息（Width/Height/Container/VideoRange/Bitrate/Size/RunTimeTicks）
//! 以及 GET /Items/{id}/PlaybackInfo 兼容。

use super::*;

struct MediaSourcesFixture {
    _tmp: tempfile::TempDir,
    app: axum::Router,
    user_id: String,
    series_id: String,
    ep1_id: String,
    ep2_id: String,
    movie_id: String,
    ep1_size: u64,
}

fn seed_media_sources_fixture() -> MediaSourcesFixture {
    let tmp = tempfile::tempdir().unwrap();
    let (app, _, _) = app(tmp.path());
    let store = Store::open(tmp.path().join("data")).unwrap();
    let user_id = store.admin_user_id().unwrap().to_string();

    let tv_root = tmp.path().join("tv");
    let show_dir = tv_root.join("Show");
    let season_dir = show_dir.join("Season 1");
    std::fs::create_dir_all(&season_dir).unwrap();
    store
        .create_library(
            MediaKind::Tv,
            "Shows",
            &[tv_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();

    let show = new_media(MediaKind::Tv, "Probe Show");
    store.insert_media(&show).unwrap();

    // E01: local MKV with HDR10 video + audio + subtitle + probed duration_ms overriding NFO runtime
    let ep1_path = season_dir.join("Probe Show S01E01.mkv");
    let ep1_bytes = b"0123456789abcdef";
    std::fs::write(&ep1_path, ep1_bytes).unwrap();
    std::fs::write(
        season_dir.join("Probe Show S01E01.nfo"),
        "<episodedetails><title>Pilot</title><season>1</season><episode>1</episode><runtime>46</runtime></episodedetails>",
    )
    .unwrap();
    publish_scanned(
        &store,
        FixtureFile {
            media_id: show.id,
            path: ep1_path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            quality_source: QualitySource::Probe,
            confidence: Confidence::High,
            ..Default::default()
        },
    );
    let ep1_file = store
        .file_coverage_by_path(&ep1_path.display().to_string())
        .unwrap()
        .unwrap()
        .file;
    store
        .put_file_meta(
            &ep1_file.file_id.to_string(),
            &library::Tracks {
                video: Some(library::VideoTrack {
                    stream_index: Some(0),
                    codec: Some("hevc".into()),
                    profile: Some("Main 10".into()),
                    width: Some(3840),
                    height: Some(1608),
                    is_default: true,
                    bit_depth: Some(10),
                    bit_rate: Some(12_000_000),
                    color_transfer: Some("smpte2084".into()),
                    field_order: Some("progressive".into()),
                    ..Default::default()
                }),
                audio: vec![library::AudioTrack {
                    stream_index: Some(1),
                    codec: Some("eac3".into()),
                    channels: Some(6),
                    channel_layout: Some("5.1(side)".into()),
                    language: Some("chi".into()),
                    title: Some("普通话 DDP".into()),
                    bit_rate: Some(640_000),
                    is_default: true,
                    ..Default::default()
                }],
                subtitles: vec![library::SubtitleTrack {
                    stream_index: Some(2),
                    codec: Some("subrip".into()),
                    language: Some("chi".into()),
                    title: Some("简体中文".into()),
                    is_default: true,
                    ..Default::default()
                }],
            },
        )
        .unwrap();
    assert!(
        store
            .publish_probe_result(
                ep1_file.file_id,
                &store::library_write::probe::ProbePublication {
                    expected: &ep1_file.version,
                    tracks_version: store::library_write::probe::CURRENT_TRACKS_VERSION,
                    resolution: Some("2160p"),
                    codec: Some("hevc"),
                    hdr: store::library_write::probe::Observed::Value(Some("HDR10")),
                    duration_ms: Some(2_742_091),
                    details: None,
                },
                0,
            )
            .unwrap()
    );

    // E02: STRM file (extensionless 302 URL) with SDR 1080p video
    let ep2_path = season_dir.join("Probe Show S01E02.strm");
    std::fs::write(&ep2_path, "http://127.0.0.1:8082/api/302?fileid=42\n").unwrap();
    publish_scanned(
        &store,
        FixtureFile {
            media_id: show.id,
            path: ep2_path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            quality_source: QualitySource::Probe,
            confidence: Confidence::High,
            ..Default::default()
        },
    );
    let ep2_file = store
        .file_coverage_by_path(&ep2_path.display().to_string())
        .unwrap()
        .unwrap()
        .file;
    store
        .put_file_meta(
            &ep2_file.file_id.to_string(),
            &library::Tracks {
                video: Some(library::VideoTrack {
                    stream_index: Some(0),
                    codec: Some("h264".into()),
                    profile: Some("High".into()),
                    width: Some(1920),
                    height: Some(1080),
                    is_default: true,
                    bit_depth: Some(8),
                    ..Default::default()
                }),
                audio: vec![library::AudioTrack {
                    stream_index: Some(1),
                    codec: Some("aac".into()),
                    channels: Some(2),
                    is_default: true,
                    ..Default::default()
                }],
                subtitles: vec![],
            },
        )
        .unwrap();
    assert!(
        store
            .publish_probe_result(
                ep2_file.file_id,
                &store::library_write::probe::ProbePublication {
                    expected: &ep2_file.version,
                    tracks_version: store::library_write::probe::CURRENT_TRACKS_VERSION,
                    resolution: Some("1080p"),
                    codec: Some("h264"),
                    hdr: store::library_write::probe::Observed::Value(None),
                    duration_ms: Some(2_100_000),
                    details: None,
                },
                0,
            )
            .unwrap()
    );

    // Also seed a Movie for /Items/Latest?Fields=MediaSources check
    let movie_root = tmp.path().join("movies");
    std::fs::create_dir_all(&movie_root).unwrap();
    store
        .create_library(
            MediaKind::Movie,
            "Movies",
            &[movie_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let movie = new_media(MediaKind::Movie, "Probe Movie");
    store.insert_media(&movie).unwrap();
    let movie_path = movie_root.join("Probe Movie.mp4");
    std::fs::write(&movie_path, b"movie-payload").unwrap();
    publish_scanned(
        &store,
        FixtureFile {
            media_id: movie.id,
            path: movie_path.display().to_string(),
            quality_source: QualitySource::Probe,
            confidence: Confidence::High,
            ..Default::default()
        },
    );

    MediaSourcesFixture {
        _tmp: tmp,
        app,
        user_id,
        series_id: work_id(show.id),
        ep1_id: unit_id(show.id, 1, 1),
        ep2_id: unit_id(show.id, 1, 2),
        movie_id: work_id(movie.id),
        ep1_size: ep1_bytes.len() as u64,
    }
}

#[tokio::test]
async fn episodes_next_up_resume_and_items_fields_return_media_sources_and_video_metadata() {
    let fx = seed_media_sources_fixture();

    // 1. GET /Shows/{id}/Episodes returns MediaSources & BaseItemDto video fields even without Fields=
    let episodes = get_json(&fx.app, &format!("/Shows/{}/Episodes", fx.series_id)).await;
    let items = episodes["Items"].as_array().unwrap();
    assert_eq!(items.len(), 2);

    let ep1 = &items[0];
    assert_eq!(ep1["Id"], fx.ep1_id);
    assert_eq!(ep1["Width"], 3840);
    assert_eq!(ep1["Height"], 1608);
    assert_eq!(ep1["Container"], "mkv");
    // Probed duration (2_742_091ms) takes precedence over rough NFO <runtime>46</runtime>.
    assert_eq!(ep1["RunTimeTicks"], 27_420_910_000i64);
    let ep1_src = &ep1["MediaSources"][0];
    assert_eq!(ep1_src["Type"], "Default");
    assert_eq!(ep1_src["Container"], "mkv");
    assert_eq!(ep1_src["Size"], fx.ep1_size);
    assert_eq!(ep1_src["Bitrate"], 12_640_000u64);
    assert_eq!(ep1_src["DefaultAudioStreamIndex"], 1);
    assert_eq!(ep1_src["DefaultSubtitleStreamIndex"], 2);
    assert_eq!(ep1_src["RunTimeTicks"], 27_420_910_000i64);
    assert_eq!(ep1_src["MediaStreams"][0]["VideoRange"], "HDR");
    assert_eq!(ep1_src["MediaStreams"][0]["VideoRangeType"], "HDR10");
    assert_eq!(ep1_src["MediaStreams"][0]["IsExternal"], false);
    assert_eq!(ep1_src["MediaStreams"][0]["IsInterlaced"], false);

    let ep2 = &items[1];
    assert_eq!(ep2["Id"], fx.ep2_id);
    assert_eq!(ep2["Width"], 1920);
    assert_eq!(ep2["Height"], 1080);
    let ep2_src = &ep2["MediaSources"][0];
    assert_eq!(ep2_src["IsRemote"], true);
    assert!(
        ep2_src["Size"].is_null(),
        "STRM sources must never report the text file size as video Size"
    );
    assert_eq!(ep2_src["MediaStreams"][0]["VideoRange"], "SDR");
    assert_eq!(ep2_src["MediaStreams"][0]["VideoRangeType"], "SDR");

    // 2. GET /Shows/NextUp returns MediaSources on playable episodes
    let next_up = get_json(&fx.app, "/Shows/NextUp").await;
    assert_eq!(next_up["Items"][0]["Id"], fx.ep1_id);
    assert!(next_up["Items"][0]["MediaSources"][0]["Id"].is_string());

    // 3. GET /Items/{id}/PlaybackInfo works on both / and /emby
    for prefix in ["", "/emby"] {
        let resp = fx
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("{prefix}/Items/{}/PlaybackInfo", fx.ep1_id))
                    .header("authorization", "Bearer admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json(resp).await;
        assert!(body["PlaySessionId"].is_string());
        assert_eq!(body["MediaSources"][0]["Container"], "mkv");
        assert_eq!(
            body["MediaSources"][0]["MediaStreams"][0]["VideoRange"],
            "HDR"
        );
    }

    // 4. Report progress so E01 appears in Resume, and verify Resume includes MediaSources
    let sid = play_session_for(&fx.app, &fx.ep1_id, None).await;
    assert_eq!(
        post_event_without_device(&fx.app, "/Sessions/Playing", &fx.ep1_id, &sid, 120_000_000)
            .await,
        StatusCode::NO_CONTENT
    );
    let resume = get_json(&fx.app, &format!("/Users/{}/Items/Resume", fx.user_id)).await;
    let resumed = resume["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["Id"] == fx.ep1_id)
        .expect("resumed episode must appear");
    assert_eq!(resumed["MediaSources"][0]["Container"], "mkv");

    // 5. /Users/{uid}/Items respects Fields=MediaSources for playable items and omits for Series
    let with_fields = get_json(
        &fx.app,
        &format!(
            "/Users/{}/Items?IncludeItemTypes=Episode&Recursive=true&Fields=Path,MediaSources",
            fx.user_id
        ),
    )
    .await;
    assert!(with_fields["Items"][0]["MediaSources"][0]["Id"].is_string());

    let without_fields = get_json(
        &fx.app,
        &format!(
            "/Users/{}/Items?IncludeItemTypes=Episode&Recursive=true",
            fx.user_id
        ),
    )
    .await;
    assert!(without_fields["Items"][0]["MediaSources"].is_null());

    let series_with_fields = get_json(
        &fx.app,
        &format!(
            "/Users/{}/Items?IncludeItemTypes=Series&Recursive=true&Fields=MediaSources",
            fx.user_id
        ),
    )
    .await;
    assert!(series_with_fields["Items"][0]["MediaSources"].is_null());

    // 6. /Users/{uid}/Items/Latest respects Fields=MediaSources for playable movies
    let latest_with_fields = get_json(
        &fx.app,
        &format!(
            "/Users/{}/Items/Latest?IncludeItemTypes=Movie&Fields=MediaSources",
            fx.user_id
        ),
    )
    .await;
    let latest_movie = latest_with_fields
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["Id"] == fx.movie_id)
        .expect("movie must appear in Latest");
    assert_eq!(latest_movie["MediaSources"][0]["Container"], "mp4");
}

#[tokio::test]
async fn episodes_list_omits_broken_strm_source_without_failing_page() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, _, _) = app(tmp.path());
    let store = Store::open(tmp.path().join("data")).unwrap();

    let tv_root = tmp.path().join("tv");
    let season_dir = tv_root.join("Show").join("Season 1");
    std::fs::create_dir_all(&season_dir).unwrap();
    store
        .create_library(
            MediaKind::Tv,
            "Shows",
            &[tv_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let show = new_media(MediaKind::Tv, "Mixed STRM");
    store.insert_media(&show).unwrap();

    let ok_strm = season_dir.join("Mixed STRM S01E01.strm");
    std::fs::write(&ok_strm, "http://127.0.0.1:8082/video.mkv\n").unwrap();
    let bad_strm = season_dir.join("Mixed STRM S01E02.strm");
    std::fs::write(&bad_strm, "   \n").unwrap();

    for (ep, path) in [(1, ok_strm), (2, bad_strm)] {
        publish_scanned(
            &store,
            FixtureFile {
                media_id: show.id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(ep),
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                ..Default::default()
            },
        );
    }

    let episodes = get_json(&app, &format!("/Shows/{}/Episodes", work_id(show.id))).await;
    let items = episodes["Items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["MediaSources"][0]["Container"], "mkv");
    assert!(items[1]["MediaSources"].is_null());
}
