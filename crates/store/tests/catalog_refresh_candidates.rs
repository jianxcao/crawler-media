use std::collections::HashSet;

use domain::{
    Confidence, EntityScope, FieldValue, LedgerId, LibraryId, Media, MediaId, MediaKind,
    MetadataAdoption, MetadataFields, MetadataPreferences, NormalizedMetadata, QualitySource,
    UnitKey,
};
use store::Store;

const DAY_SECS: i64 = 86_400;
const NOW_SECS: i64 = 1_766_620_800; // 2025-12-25T00:00:00Z

fn ns(secs: i64) -> i64 {
    secs * 1_000_000_000
}

fn make_media(kind: MediaKind, title: &str, tmdb_id: Option<&str>) -> Media {
    Media {
        id: MediaId::new(),
        kind,
        title: title.into(),
        year: Some(2025),
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: tmdb_id.map(str::to_string),
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    }
}

fn publish_file(
    store: &Store,
    library_id: &LibraryId,
    media: &Media,
    path: &str,
    unit: UnitKey,
    mtime_secs: i64,
) {
    let root = store
        .list_libraries()
        .unwrap()
        .into_iter()
        .find(|l| l.id == library_id.to_string())
        .unwrap()
        .root_paths[0]
        .clone();
    let full_path = root.join(path);
    std::fs::create_dir_all(full_path.parent().unwrap()).unwrap();
    std::fs::write(&full_path, b"video").unwrap();
    store
        .insert_scanned_files(
            &[store::ScannedLedger {
                file_id: LedgerId::new(),
                media_id: media.id,
                path: full_path.display().to_string(),
                units: vec![unit],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: "v-scan".into(),
                source_digest: None,
                size_bytes: Some(1024),
                created_ns: Some(ns(mtime_secs)),
                modified_ns: Some(ns(mtime_secs)),
                artwork: Default::default(),
                observations: Vec::new(),
            }],
            mtime_secs * 1000,
        )
        .unwrap();
}

fn adopt_work_status(store: &Store, media: &Media, status: Option<&str>, end_date: Option<&str>) {
    let mut fields = MetadataFields {
        title: FieldValue::Value(media.title.clone()),
        ..Default::default()
    };
    if let Some(status) = status {
        fields.status = FieldValue::Value(status.to_string());
    }
    if let Some(end_date) = end_date {
        fields.end_date = FieldValue::Value(end_date.to_string());
    }
    let rev = store.media_revision(media.id).unwrap().unwrap_or(0);
    store
        .adopt_metadata(
            &MetadataAdoption {
                media_id: media.id,
                scope: EntityScope::Work,
                locale: "zh-CN".into(),
                source: "tmdb".into(),
                provider_entity_id: media.tmdb_id.clone().unwrap_or_else(|| "1".into()),
                provider_work_id: media.tmdb_id.clone().unwrap_or_else(|| "1".into()),
                fetched_at: NOW_SECS * 1000,
                normalized: NormalizedMetadata {
                    fields,
                    field_origins: Default::default(),
                },
                expected_revision: Some(rev),
                preferences: MetadataPreferences {
                    language_priority: vec!["zh-CN".into()],
                    cert_country_priority: Vec::new(),
                },
            },
            NOW_SECS * 1000,
        )
        .unwrap();
}

fn adopt_episode_air_date(store: &Store, media: &Media, season: u32, episode: u32, air_date: &str) {
    let fields = MetadataFields {
        title: FieldValue::Value(format!("Ep {episode}")),
        air_date: FieldValue::Value(air_date.to_string()),
        ..Default::default()
    };
    let rev = store.media_revision(media.id).unwrap().unwrap_or(0);
    store
        .adopt_metadata(
            &MetadataAdoption {
                media_id: media.id,
                scope: EntityScope::Episode { season, episode },
                locale: "zh-CN".into(),
                source: "tmdb".into(),
                provider_entity_id: format!("ep:{season}:{episode}"),
                provider_work_id: media.tmdb_id.clone().unwrap_or_else(|| "1".into()),
                fetched_at: NOW_SECS * 1000,
                normalized: NormalizedMetadata {
                    fields,
                    field_origins: Default::default(),
                },
                expected_revision: Some(rev),
                preferences: MetadataPreferences {
                    language_priority: vec!["zh-CN".into()],
                    cert_country_priority: Vec::new(),
                },
            },
            NOW_SECS * 1000,
        )
        .unwrap();
}

#[test]
fn lists_recent_ongoing_and_active_subscribe_candidates_with_guards() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();

    let movies_dir = dir.path().join("movies");
    let tv_dir = dir.path().join("tv");
    let frozen_dir = dir.path().join("frozen");
    let video_dir = dir.path().join("videos");
    for d in [&movies_dir, &tv_dir, &frozen_dir, &video_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let movie_lib: LibraryId = store
        .create_library(
            MediaKind::Movie,
            "Movies",
            &[movies_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    let tv_lib: LibraryId = store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[tv_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    let frozen_lib: LibraryId = store
        .create_library(
            MediaKind::Movie,
            "Frozen",
            &[frozen_dir.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();
    let video_lib: LibraryId = store
        .create_library(
            MediaKind::Video,
            "Videos",
            &[video_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id
        .parse()
        .unwrap();

    // 1. Recent movie (added 3 days ago) -> INCLUDED (recent=true, in_library=true)
    let recent_movie = make_media(MediaKind::Movie, "Recent Movie", Some("101"));
    store.insert_media(&recent_movie).unwrap();
    publish_file(
        &store,
        &movie_lib,
        &recent_movie,
        "recent.mkv",
        UnitKey::WHOLE,
        NOW_SECS - 3 * DAY_SECS,
    );

    // 2. Old movie (added 30 days ago) -> EXCLUDED
    let old_movie = make_media(MediaKind::Movie, "Old Movie", Some("102"));
    store.insert_media(&old_movie).unwrap();
    publish_file(
        &store,
        &movie_lib,
        &old_movie,
        "old.mkv",
        UnitKey::WHOLE,
        NOW_SECS - 30 * DAY_SECS,
    );

    // 3. Old ended TV (added 30 days ago, status=Ended) -> EXCLUDED
    let ended_tv = make_media(MediaKind::Tv, "Ended TV", Some("201"));
    store.insert_media(&ended_tv).unwrap();
    publish_file(
        &store,
        &tv_lib,
        &ended_tv,
        "ended/S01E01.mkv",
        UnitKey::new(1, 1),
        NOW_SECS - 30 * DAY_SECS,
    );
    adopt_work_status(&store, &ended_tv, Some("Ended"), Some("2025-12-20"));

    // 4. Ongoing TV with recent activity (added 40 days ago, Returning Series, episode aired 10 days ago) -> INCLUDED
    let active_ongoing_tv = make_media(MediaKind::Tv, "Active Ongoing TV", Some("202"));
    store.insert_media(&active_ongoing_tv).unwrap();
    publish_file(
        &store,
        &tv_lib,
        &active_ongoing_tv,
        "active/S01E01.mkv",
        UnitKey::new(1, 1),
        NOW_SECS - 40 * DAY_SECS,
    );
    adopt_work_status(
        &store,
        &active_ongoing_tv,
        Some("Returning Series"),
        Some("2025-01-01"),
    );
    adopt_episode_air_date(&store, &active_ongoing_tv, 1, 1, "2025-12-15");

    // 5. Ongoing TV without status yet (added 30 days ago, no episode air dates) -> INCLUDED
    let unknown_status_tv = make_media(MediaKind::Tv, "No Status TV", Some("203"));
    store.insert_media(&unknown_status_tv).unwrap();
    publish_file(
        &store,
        &tv_lib,
        &unknown_status_tv,
        "nostatus/S01E01.mkv",
        UnitKey::new(1, 1),
        NOW_SECS - 30 * DAY_SECS,
    );

    // 6. Stale ongoing TV (added 120d ago, Returning Series, end_date & ep air_date > 90d, no active sub) -> EXCLUDED
    let stale_ongoing_tv = make_media(MediaKind::Tv, "Stale Ongoing TV", Some("204"));
    store.insert_media(&stale_ongoing_tv).unwrap();
    publish_file(
        &store,
        &tv_lib,
        &stale_ongoing_tv,
        "stale/S01E01.mkv",
        UnitKey::new(1, 1),
        NOW_SECS - 120 * DAY_SECS,
    );
    adopt_work_status(
        &store,
        &stale_ongoing_tv,
        Some("Returning Series"),
        Some("2024-01-01"),
    );
    adopt_episode_air_date(&store, &stale_ongoing_tv, 1, 1, "2024-01-01");

    // 7. Stale ongoing TV WITH active subscribe -> INCLUDED
    let sub_stale_tv = make_media(MediaKind::Tv, "Subbed Stale TV", Some("205"));
    store.insert_media(&sub_stale_tv).unwrap();
    publish_file(
        &store,
        &tv_lib,
        &sub_stale_tv,
        "substale/S01E01.mkv",
        UnitKey::new(1, 1),
        NOW_SECS - 120 * DAY_SECS,
    );
    adopt_work_status(
        &store,
        &sub_stale_tv,
        Some("Returning Series"),
        Some("2024-01-01"),
    );
    adopt_episode_air_date(&store, &sub_stale_tv, 1, 1, "2024-01-01");

    // 8. Active subscribe NOT in any library (has tmdb_id) -> INCLUDED (in_library=false)
    let sub_only_movie = make_media(MediaKind::Movie, "Sub Only", Some("301"));
    store.insert_media(&sub_only_movie).unwrap();

    // 9. Active subscribe without tmdb_id -> EXCLUDED
    let sub_no_tmdb = make_media(MediaKind::Movie, "Sub No TMDB", None);
    store.insert_media(&sub_no_tmdb).unwrap();

    // 10. Recent movie without tmdb_id -> EXCLUDED
    let recent_no_tmdb = make_media(MediaKind::Movie, "Recent No TMDB", None);
    store.insert_media(&recent_no_tmdb).unwrap();
    publish_file(
        &store,
        &movie_lib,
        &recent_no_tmdb,
        "notmdb.mkv",
        UnitKey::WHOLE,
        NOW_SECS - DAY_SECS,
    );

    // 11. Recent video item -> EXCLUDED
    let recent_video = make_media(MediaKind::Video, "Recent Video", Some("401"));
    store.insert_media(&recent_video).unwrap();
    publish_file(
        &store,
        &video_lib,
        &recent_video,
        "vid.mkv",
        UnitKey::WHOLE,
        NOW_SECS - DAY_SECS,
    );

    // 12. Recent movie only in non-ready (frozen) library -> EXCLUDED
    let frozen_movie = make_media(MediaKind::Movie, "Frozen Movie", Some("501"));
    store.insert_media(&frozen_movie).unwrap();
    publish_file(
        &store,
        &frozen_lib,
        &frozen_movie,
        "frozen.mkv",
        UnitKey::WHOLE,
        NOW_SECS - DAY_SECS,
    );
    let lib_conn = rusqlite::Connection::open(dir.path().join("data/library.db")).unwrap();
    lib_conn
        .execute(
            "UPDATE libraries SET lifecycle_state = 'frozen' WHERE library_id = ?1",
            rusqlite::params![frozen_lib.to_string()],
        )
        .unwrap();

    let active_subs: HashSet<MediaId> = [sub_stale_tv.id, sub_only_movie.id, sub_no_tmdb.id]
        .into_iter()
        .collect();

    let candidates = store
        .list_catalog_refresh_candidates(NOW_SECS, 14, true, 90, &active_subs)
        .unwrap();
    let ids: HashSet<MediaId> = candidates.iter().map(|c| c.media_id).collect();
    assert_eq!(
        ids,
        [
            recent_movie.id,
            active_ongoing_tv.id,
            unknown_status_tv.id,
            sub_stale_tv.id,
            sub_only_movie.id,
        ]
        .into_iter()
        .collect()
    );

    let find = |id: MediaId| candidates.iter().find(|c| c.media_id == id).unwrap();
    assert!(find(recent_movie.id).recent && find(recent_movie.id).in_library);
    assert!(find(active_ongoing_tv.id).ongoing_tv && !find(active_ongoing_tv.id).recent);
    assert!(find(unknown_status_tv.id).ongoing_tv);
    assert!(find(sub_only_movie.id).active_subscribe && !find(sub_only_movie.id).in_library);

    // recent_days=0 disables recent-added matching
    let no_recent = store
        .list_catalog_refresh_candidates(NOW_SECS, 0, true, 90, &active_subs)
        .unwrap();
    assert!(!no_recent.iter().any(|c| c.media_id == recent_movie.id));
    assert!(no_recent.iter().any(|c| c.media_id == active_ongoing_tv.id));

    // include_ongoing_tv=false disables ongoing TV matching (sub_stale_tv stays via active subscribe)
    let no_ongoing = store
        .list_catalog_refresh_candidates(NOW_SECS, 14, false, 90, &active_subs)
        .unwrap();
    let no_ongoing_ids: HashSet<MediaId> = no_ongoing.iter().map(|c| c.media_id).collect();
    assert_eq!(
        no_ongoing_ids,
        [recent_movie.id, sub_stale_tv.id, sub_only_movie.id]
            .into_iter()
            .collect()
    );
}
