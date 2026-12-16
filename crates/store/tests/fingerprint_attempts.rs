use store::{Store, StoredFingerprintAttempt, StoredFingerprintSample};

fn attempt(attempt_id: &str, status: &str) -> StoredFingerprintAttempt {
    StoredFingerprintAttempt {
        attempt_id: attempt_id.into(),
        job_id: "job-1".into(),
        ledger_id: "ledger-1".into(),
        kind: "intro".into(),
        window_start_ms: 100_000,
        window_end_ms: 140_000,
        phase: "seed_capture".into(),
        started_at_ms: 1_000,
        finished_at_ms: Some(2_000),
        status: status.into(),
        error_kind: None,
        metrics_json: "{\"input_bytes\":null,\"measurement_complete\":false}".into(),
    }
}

#[test]
fn attempt_and_sample_commit_together() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().join("data")).unwrap();

    let att = attempt("att-1", "running");
    store.begin_fingerprint_attempt(&att).unwrap();

    let completed_att = attempt("att-1", "succeeded");
    let sample = StoredFingerprintSample {
        sample_id: "s-1".into(),
        ledger_id: "ledger-1".into(),
        source_version: "v1".into(),
        capture_profile_key: "prof-1".into(),
        kind: "intro".into(),
        window_start_ms: 100_000,
        window_end_ms: 140_000,
        pcm_duration_ms: Some(40_000),
        fingerprint: vec![1, 2, 3],
        captured_job_id: "job-1".into(),
        captured_at_ms: 2_000,
        metrics_json: "{}".into(),
    };

    store
        .complete_fingerprint_attempt(&completed_att, Some(&sample))
        .unwrap();

    // Query sample
    let q = store::FingerprintSampleQuery {
        ledger_id: "ledger-1".into(),
        source_version: "v1".into(),
        capture_profile_key: "prof-1".into(),
        kind: "intro".into(),
        window_start_ms: 100_000,
        window_end_ms: 140_000,
        captured_job_id: None,
    };
    let samples = store.find_covering_fingerprint_samples(&q).unwrap();
    assert_eq!(samples.len(), 1);
}

#[test]
fn interrupted_attempt_preserves_unknown_byte_measurement() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().join("data")).unwrap();

    let att = StoredFingerprintAttempt {
        attempt_id: "att-interrupted".into(),
        job_id: "job-crash".into(),
        ledger_id: "ledger-crash".into(),
        kind: "intro".into(),
        window_start_ms: 0,
        window_end_ms: 180_000,
        phase: "seed_capture".into(),
        started_at_ms: 10_000,
        finished_at_ms: None,
        status: "running".into(),
        error_kind: None,
        metrics_json: "{\"input_bytes\":null,\"measurement_complete\":false}".into(),
    };
    store.begin_fingerprint_attempt(&att).unwrap();

    // Recover jobs / recover interrupted attempts
    store
        .recover_interrupted_fingerprint_attempts("job-crash")
        .unwrap();

    let recovered = store
        .get_fingerprint_attempt("att-interrupted")
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, "interrupted");
    assert!(recovered.metrics_json.contains("\"input_bytes\":null"));
    assert!(
        recovered
            .metrics_json
            .contains("\"measurement_complete\":false")
    );
}

#[test]
fn put_and_read_probe_sampling_plan_and_outcome() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(temp.path().join("data")).unwrap();

    let media_id = domain::MediaId::new();
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: domain::MediaKind::Tv,
            title: "Sampling plan".into(),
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
    let root = temp.path().join("tv");
    store
        .create_library(
            domain::MediaKind::Tv,
            "Sampling plan",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let file = store::test_support::publish_fixture_file(
        &store,
        &store::test_support::FixtureFile {
            media_id,
            path: root.join("S01E01.mkv").display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let ledger_id = file.file_id.to_string();
    let unit = store::ProbeJobUnitSpec {
        ledger_id: &ledger_id,
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    };
    assert!(
        store
            .create_probe_job(
                "job-plan",
                "marker_refresh",
                &media_id.to_string(),
                Some(1),
                "scope-1",
                &[unit],
            )
            .unwrap()
    );

    store
        .put_probe_sampling_plan("job-plan", &ledger_id, "{\"mode\":\"adaptive\"}")
        .unwrap();
    store
        .put_probe_detection_outcome("job-plan", &ledger_id, "{\"result\":\"detected\"}")
        .unwrap();

    let units = store.probe_job_units("job-plan").unwrap();
    assert_eq!(units.len(), 1);
    assert_eq!(
        units[0].sampling_plan_json.as_deref(),
        Some("{\"mode\":\"adaptive\"}")
    );
    assert_eq!(
        units[0].detection_outcome_json.as_deref(),
        Some("{\"result\":\"detected\"}")
    );
}

fn seed_long_season_fixture(
    store: &Store,
    root: &std::path::Path,
) -> (domain::MediaId, Vec<String>, String, String) {
    let media_id = domain::MediaId::new();
    store
        .insert_media(&domain::Media {
            id: media_id,
            kind: domain::MediaKind::Tv,
            title: "Long Season".into(),
            year: Some(2025),
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    std::fs::create_dir_all(root).unwrap();
    store
        .create_library(
            domain::MediaKind::Tv,
            "Long Season",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let s1_files: Vec<String> = (1..=65)
        .map(|ep| {
            store::test_support::publish_fixture_file(
                store,
                &store::test_support::FixtureFile {
                    media_id,
                    path: root.join(format!("S01E{ep:02}.mkv")).display().to_string(),
                    season: Some(1),
                    episode: Some(ep),
                    ..Default::default()
                },
            )
            .unwrap()
            .file_id
            .to_string()
        })
        .collect();
    let s2_file = store::test_support::publish_fixture_file(
        store,
        &store::test_support::FixtureFile {
            media_id,
            path: root.join("S02E01.mkv").display().to_string(),
            season: Some(2),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap()
    .file_id
    .to_string();
    let multi_fid = domain::LedgerId::new();
    let multi_path = root.join("S01E66E67.mkv");
    std::fs::write(&multi_path, b"multi").unwrap();
    store
        .insert_scanned_files(
            &[store::ScannedLedger {
                file_id: multi_fid,
                media_id,
                path: multi_path.display().to_string(),
                units: vec![domain::UnitKey::new(1, 66), domain::UnitKey::new(1, 67)],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: domain::QualitySource::Release,
                confidence: domain::Confidence::High,
                filter_score: None,
                source_version: "sv-multi".into(),
                source_digest: None,
                size_bytes: None,
                created_ns: None,
                modified_ns: None,
                artwork: Default::default(),
                observations: Vec::new(),
            }],
            1,
        )
        .unwrap();
    (media_id, s1_files, s2_file, multi_fid.to_string())
}

#[test]
fn list_season_fingerprint_attempts_selects_latest_across_more_than_64_episodes() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(temp.path().join("data")).unwrap();
    let (media_id, s1_files, s2_file, multi_fid_str) =
        seed_long_season_fixture(&store, &temp.path().join("tv"));

    let insert_att = |id: &str, ledger_id: &str, started_at_ms: i64, status: &str| {
        store
            .complete_fingerprint_attempt(
                &StoredFingerprintAttempt {
                    attempt_id: id.into(),
                    job_id: "job-s1".into(),
                    ledger_id: ledger_id.into(),
                    kind: "intro".into(),
                    window_start_ms: 0,
                    window_end_ms: 60_000,
                    phase: "scheduled_capture".into(),
                    started_at_ms,
                    finished_at_ms: Some(started_at_ms + 500),
                    status: status.into(),
                    error_kind: (status == "failed").then(|| "timeout".into()),
                    metrics_json: "{}".into(),
                },
                None,
            )
            .unwrap();
    };

    // 1. Only S01E01 has an attempt (plus an S02E01 attempt) -> must be returned for season 1!
    insert_att("latest-e01", &s1_files[0], 50_000, "failed");
    insert_att("s2-noise", &s2_file, 99_999, "succeeded");
    assert!(
        store
            .list_season_fingerprint_attempts(media_id, 1, 0)
            .unwrap()
            .is_empty()
    );
    let rows = store
        .list_season_fingerprint_attempts(media_id, 1, 48)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attempt_id, "latest-e01");

    // 2. Insert 49 more attempts across different episodes + multi-unit file + non-terminal running attempt.
    for i in 0..48 {
        let status = if i % 2 == 0 { "succeeded" } else { "failed" };
        insert_att(
            &format!("att-{i:02}"),
            &s1_files[(i % 65) as usize],
            10_000 + (i as i64) * 100,
            status,
        );
    }
    insert_att("multi-latest", &multi_fid_str, 60_000, "succeeded");
    insert_att("running-ignored", &s1_files[0], 70_000, "running");

    let recent = store
        .list_season_fingerprint_attempts(media_id, 1, 48)
        .unwrap();
    assert_eq!(recent.len(), 48);
    assert!(recent.iter().all(|r| r.attempt_id != "s2-noise"));
    assert!(recent.iter().all(|r| r.attempt_id != "running-ignored"));
    assert!(
        recent
            .iter()
            .all(|r| r.attempt_id != "att-00" && r.attempt_id != "att-01")
    );
    assert_eq!(
        recent
            .iter()
            .filter(|r| r.attempt_id == "multi-latest")
            .count(),
        1,
        "multi-unit file covering two episodes must not duplicate attempts"
    );
    assert_eq!(recent[46].attempt_id, "latest-e01");
    assert_eq!(recent[47].attempt_id, "multi-latest");
}

#[test]
fn capture_attempt_budget_reads_only_the_requested_episode_and_kind() {
    use store::stats::StatsScope;

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(temp.path().join("data")).unwrap();
    store.relax_sync_for_scale_seed();
    for (i, status) in ["succeeded", "failed", "cancelled", "running"]
        .into_iter()
        .enumerate()
    {
        let mut row = attempt(&format!("own-{i}"), status);
        row.started_at_ms += i as i64;
        if i == 3 {
            row.window_start_ms = 120_000;
        }
        store.begin_fingerprint_attempt(&row).unwrap();
    }
    let mut outro = attempt("own-outro", "failed");
    outro.kind = "outro".into();
    store.begin_fingerprint_attempt(&outro).unwrap();
    let mut previous_job = attempt("old-job", "succeeded");
    previous_job.job_id = "job-0".into();
    store.begin_fingerprint_attempt(&previous_job).unwrap();
    let measure = || {
        let (windows, stats) = store.with_stats(StatsScope::Library, || {
            store.fingerprint_attempt_windows_for_target("job-1", "ledger-1", "intro")
        });
        assert_eq!(
            windows.unwrap(),
            [
                (100_000, 140_000),
                (100_000, 140_000),
                (100_000, 140_000),
                (120_000, 140_000)
            ]
        );
        stats.vm_steps
    };
    let small = measure();
    store
        .with_writer(store::Db::Library, |conn| {
            conn.execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO fingerprint_attempts
             SELECT 'noise-'||i,'job-1','other-episode-'||i,'intro',
                    0,180000,'seed_capture',0,1,'failed',NULL,'{}' FROM n",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let large = measure();
    println!("capture budget SQLite VM steps: baseline {small}, large season {large}");
    assert!(small > 0 && large <= small + 100, "{small} -> {large}");
}
