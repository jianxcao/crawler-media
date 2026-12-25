use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource};
use store::test_support::FixtureFile;
use store::{FingerprintCacheEntry, Store};

/// `file_details` has a foreign key to `library_files`, so a details fixture
/// needs a real published file row.
fn seed_file(store: &Store, root: &std::path::Path, title: &str) -> String {
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: title.into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    store
        .create_library(
            MediaKind::Movie,
            &format!("lib-{title}"),
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let row = FixtureFile {
        file_id: Some(LedgerId::new()),
        media_id: media.id,
        path: root.join(format!("{title}.mkv")).display().to_string(),
        season: None,
        episode: None,
        resolution: None,
        codec: None,
        hdr: None,
        quality_source: QualitySource::Release,
        confidence: Confidence::High,
        filter_score: None,
        ..Default::default()
    };
    store::test_support::publish_fixture_file(store, &row).unwrap();
    row.file_id.expect("fixture file id").to_string()
}

fn entry(cache_key: &str) -> FingerprintCacheEntry {
    FingerprintCacheEntry {
        cache_key: cache_key.into(),
        algorithm_version: 1,
        sample_duration_secs: 180,
        media_duration_ms: Some(2_700_000),
        intro: marker::CapturedFingerprint {
            window: marker::SampleWindow::new(0, 180_000),
            words: vec![1, 3, 5, 7],
            pcm_duration_ms: Some(180_000),
            metrics: marker::CaptureMetrics::default(),
        },
        outro: Some(marker::CapturedFingerprint {
            window: marker::SampleWindow::new(2_520_000, 2_700_000),
            words: vec![2, 4, 6, 8],
            pcm_duration_ms: Some(180_000),
            metrics: marker::CaptureMetrics::default(),
        }),
    }
}

#[test]
fn fingerprint_cache_survives_reopen_and_can_be_invalidated_by_version() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let ledger_id = "episode-ledger";

    let store = Store::open(&data).unwrap();
    store
        .put_fingerprint_cache(ledger_id, &entry("source-v1-profile-v1"))
        .unwrap();
    drop(store);

    let store = Store::open(&data).unwrap();
    let cached = store.get_fingerprint_cache(ledger_id).unwrap().unwrap();
    assert_eq!(cached.cache_key, "source-v1-profile-v1");
    assert_eq!(cached.intro.words, vec![1, 3, 5, 7]);
    assert_eq!(cached.outro.unwrap().words, vec![2, 4, 6, 8]);
    assert_eq!(cached.media_duration_ms, Some(2_700_000));

    store
        .put_fingerprint_cache(ledger_id, &entry("source-v2-profile-v1"))
        .unwrap();
    assert_eq!(
        store
            .get_fingerprint_cache(ledger_id)
            .unwrap()
            .unwrap()
            .cache_key,
        "source-v2-profile-v1"
    );
}

#[test]
fn deleting_file_metadata_also_deletes_its_fingerprint_cache() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().join("data")).unwrap();
    store
        .put_fingerprint_cache("episode-ledger", &entry("source-v1-profile-v1"))
        .unwrap();

    store
        .delete_file_meta_by_ledger_id("episode-ledger")
        .unwrap();

    assert!(
        store
            .get_fingerprint_cache("episode-ledger")
            .unwrap()
            .is_none()
    );
}

#[test]
fn stream_duration_and_source_version_are_persisted_with_media_information() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().join("data")).unwrap();
    let file_id = seed_file(&store, &temp.path().join("media"), "details");
    let tracks = library::Tracks {
        video: Some(library::VideoTrack {
            duration_secs: Some(2_700.0),
            ..library::VideoTrack::default()
        }),
        audio: Vec::new(),
        subtitles: Vec::new(),
    };

    store
        .put_file_meta_versioned(&file_id, &tracks, None, Some(2_700_000))
        .unwrap();

    assert_eq!(store.get_file_meta(&file_id).unwrap(), Some(tracks));
    let parsed: LedgerId = file_id.parse().unwrap();
    let source_version = store
        .file_details_batch(&[parsed])
        .unwrap()
        .remove(&parsed)
        .unwrap()
        .source_version;
    assert_eq!(
        store
            .get_media_info_cache_version(&file_id)
            .unwrap()
            .unwrap(),
        store::MediaInfoCacheVersion {
            source_version,
            format_duration_ms: Some(2_700_000),
        }
    );
}

#[test]
fn full_capture_cache_roundtrip_preserves_rms_diagnostics_and_actual_windows() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let mut cache = entry("source-profile-mapping");
    cache.intro.metrics.pcm_frame_ms = 20;
    cache.intro.metrics.pcm_rms_dbfs_milli = (0..9_000).map(|n| -20_000 - n).collect();
    cache.intro.metrics.pcm_timeline = marker::PcmTimeline::Contiguous;
    cache.intro.metrics.contiguous_pcm_start_ms = Some(0);
    cache.intro.metrics.ffmpeg_stderr_tail = Some("same capture diagnostics".into());
    cache.outro.as_mut().unwrap().metrics = cache.intro.metrics.clone();
    store.put_fingerprint_cache("capture", &cache).unwrap();
    assert_eq!(store.get_fingerprint_cache("capture").unwrap(), Some(cache));
}

#[test]
fn owned_capture_columns_outlive_snapshot_and_prepared_publication_is_immutable() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let id = seed_file(&store, &temp.path().join("media"), "owned-cache");
    let file = store
        .file_coverage_by_id(id.parse().unwrap())
        .unwrap()
        .unwrap()
        .file;
    let before = entry("before");
    store.put_fingerprint_cache(&id, &before).unwrap();
    let raw = store
        .with_read_snapshot(
            &[store::Db::Library],
            std::time::Duration::from_secs(1),
            || store.read_fingerprint_cache(&id).unwrap().unwrap(),
        )
        .unwrap();
    let mut next = entry("prepared");
    let prepared = next.prepare().unwrap();
    next.intro.words = vec![999];
    store
        .library_write(|db| db.put_fingerprint_cache_checked(&id, Some(&file.version), &prepared))
        .unwrap();
    assert_eq!(
        raw.decode().unwrap(),
        before,
        "owned raw payload is the previous coherent snapshot"
    );
    assert_eq!(
        store.get_fingerprint_cache(&id).unwrap(),
        Some(entry("prepared")),
        "publication binds immutable preencoded captures"
    );
}

#[test]
fn insert_cached_sample_if_current_checks_active_unit_source_cache_and_conflict() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path()).unwrap();
    let root = temp.path().join("media");
    let media = Media {
        id: MediaId::new(),
        kind: MediaKind::Tv,
        title: "cached-sample".into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    let lib = store
        .create_library(
            MediaKind::Tv,
            "lib-cached-sample",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&lib.id, true, true)
        .unwrap();
    let row = FixtureFile {
        file_id: Some(LedgerId::new()),
        media_id: media.id,
        path: root.join("S01E01.mkv").display().to_string(),
        season: Some(1),
        episode: Some(1),
        resolution: None,
        codec: None,
        hdr: None,
        quality_source: QualitySource::Release,
        confidence: Confidence::High,
        filter_score: None,
        ..Default::default()
    };
    store::test_support::publish_fixture_file(&store, &row).unwrap();
    let id = row.file_id.expect("fixture file id").to_string();
    let file = store
        .file_coverage_by_id(id.parse().unwrap())
        .unwrap()
        .unwrap()
        .file;
    let expected_source = marker::CaptureSourceFacts {
        audio_stream_index: 0,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/16000".into()),
        codec_name: Some("aac".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(2),
        provenance: "fixture".into(),
    };
    let tracks = library::Tracks {
        video: Some(library::VideoTrack {
            stream_index: Some(0),
            codec: Some("h264".into()),
            width: Some(1920),
            height: Some(1080),
            ..Default::default()
        }),
        audio: vec![library::AudioTrack {
            capture_source: Some(expected_source),
            stream_index: Some(0),
            codec: Some("aac".into()),
            channels: Some(2),
            sample_rate: Some("48000".into()),
            is_default: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    store
        .put_file_meta_versioned(
            &id,
            &tracks,
            Some(&file.version.source_version),
            Some(2_700_000),
        )
        .unwrap();
    let expected_source = library::capture_source(&tracks, Some(0)).unwrap();
    let cache = entry("cache-key-1");
    store.put_fingerprint_cache(&id, &cache).unwrap();
    let raw = store.read_fingerprint_cache(&id).unwrap().unwrap();
    assert!(raw.captured_at_ms() > 0);
    let sample = store::StoredFingerprintSample {
        sample_id: "samp-cache-1".into(),
        ledger_id: id.clone(),
        source_version: file.version.source_version.clone(),
        capture_profile_key: "prof-1".into(),
        kind: "intro".into(),
        window_start_ms: 0,
        window_end_ms: 180_000,
        pcm_duration_ms: Some(180_000),
        fingerprint: vec![1, 3, 5, 7],
        captured_job_id: "cache:cache-key-1".into(),
        captured_at_ms: raw.captured_at_ms(),
        metrics_json: "{}".into(),
    };
    let fp_json = serde_json::to_string(&sample.fingerprint).unwrap();

    // Without an active fingerprint unit, insert is rejected as SourceChanged.
    let res = store
        .library_write(|db| {
            db.insert_cached_sample_if_current(
                "job-1",
                &file,
                Some(0),
                &expected_source,
                &raw,
                &sample,
                &fp_json,
            )
        })
        .unwrap();
    assert_eq!(res, store::CachedSampleInsert::SourceChanged);

    let unit = store::ProbeJobUnitSpec {
        ledger_id: &id,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: true,
        overwrite_markers: false,
        reuse_media_info_cache: true,
    };
    assert!(
        store
            .library_write(|db| {
                db.create_probe_job_at_stage(
                    "job-1",
                    "fingerprint_probe",
                    &file.media_id.to_string(),
                    Some(1),
                    &format!("ledger:{id}"),
                    &[unit],
                    store::ProbeDispatchStage::Fingerprint,
                )
            })
            .unwrap()
    );

    // Matching active unit, file version, audio track, and cache row succeeds.
    let inserted = store
        .library_write(|db| {
            db.insert_cached_sample_if_current(
                "job-1",
                &file,
                Some(0),
                &expected_source,
                &raw,
                &sample,
                &fp_json,
            )
        })
        .unwrap();
    assert_eq!(inserted, store::CachedSampleInsert::Inserted);
    assert_eq!(
        store
            .fingerprint_sample_by_id("samp-cache-1")
            .unwrap()
            .unwrap()
            .captured_job_id,
        "cache:cache-key-1"
    );

    // Second insert on the same unique key returns Conflict without overwriting.
    let mut competing = sample.clone();
    competing.sample_id = "samp-cache-2".into();
    competing.captured_job_id = "job-other".into();
    let conflict = store
        .library_write(|db| {
            db.insert_cached_sample_if_current(
                "job-1",
                &file,
                Some(0),
                &expected_source,
                &raw,
                &competing,
                &fp_json,
            )
        })
        .unwrap();
    assert_eq!(conflict, store::CachedSampleInsert::Conflict);
    assert!(
        store
            .fingerprint_sample_by_id("samp-cache-2")
            .unwrap()
            .is_none()
    );

    // Exact existing row can be conditionally replaced; wrong snapshot conflicts.
    let existing = store
        .find_exact_fingerprint_sample_read(
            &id,
            &sample.source_version,
            "prof-1",
            "intro",
            0,
            180_000,
        )
        .unwrap()
        .unwrap();
    let mut stale_existing = existing.clone();
    // Corrupt fingerprint JSON mismatch simulates concurrent update.
    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    db.execute(
        "UPDATE fingerprint_samples SET metrics_json = '{\"changed\":true}' WHERE sample_id = 'samp-cache-1'",
        [],
    )
    .unwrap();
    let wrong = store
        .library_write(|db| {
            db.replace_invalid_cached_sample_if_current(
                "job-1",
                &file,
                Some(0),
                &expected_source,
                &raw,
                &stale_existing,
                &competing,
                &fp_json,
            )
        })
        .unwrap();
    assert_eq!(wrong, store::CachedSampleInsert::Conflict);
    stale_existing = store
        .find_exact_fingerprint_sample_read(
            &id,
            &sample.source_version,
            "prof-1",
            "intro",
            0,
            180_000,
        )
        .unwrap()
        .unwrap();
    let replaced = store
        .library_write(|db| {
            db.replace_invalid_cached_sample_if_current(
                "job-1",
                &file,
                Some(0),
                &expected_source,
                &raw,
                &stale_existing,
                &competing,
                &fp_json,
            )
        })
        .unwrap();
    assert_eq!(replaced, store::CachedSampleInsert::Inserted);
    assert_eq!(
        store
            .fingerprint_sample_by_id("samp-cache-2")
            .unwrap()
            .unwrap()
            .captured_job_id,
        "job-other"
    );

    // Mutated cache row is detected even if captured_at_ms happens to match.
    let mut changed_cache = cache.clone();
    changed_cache.intro.words = vec![9, 9, 9];
    store.put_fingerprint_cache(&id, &changed_cache).unwrap();
    db.execute(
        "UPDATE fingerprint_cache SET captured_at_ms = ?1 WHERE file_id = ?2",
        rusqlite::params![raw.captured_at_ms(), id],
    )
    .unwrap();
    let stale_cache = store
        .library_write(|db| {
            db.insert_cached_sample_if_current(
                "job-1",
                &file,
                Some(0),
                &expected_source,
                &raw,
                &competing,
                &fp_json,
            )
        })
        .unwrap();
    assert_eq!(stale_cache, store::CachedSampleInsert::CacheChanged);
}
