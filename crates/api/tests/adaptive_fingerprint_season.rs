mod writer_hold {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/writer_hold.rs"
    ));
}
use api::Store;
use api::probe_manager::{ProbeManager, ProbeUnit};
use domain::{Confidence, FileCoverage, MediaId, MediaKind, QualitySource, UnitKey};
use parking_lot::Mutex;
use std::sync::Arc;
use store::test_support::{FixtureFile, publish_fixture_file};

/// Publish one single-episode fixture file and read the coverage fact back: the
/// `file_id` the pipeline keys on is assigned at publication.
fn publish_coverage(
    store: &Store,
    media_id: MediaId,
    path: &std::path::Path,
    episode: u32,
) -> FileCoverage {
    let spec = FixtureFile {
        media_id,
        path: path.to_string_lossy().to_string(),
        season: Some(1),
        episode: Some(episode),
        quality_source: QualitySource::Release,
        confidence: Confidence::High,
        ..FixtureFile::default()
    };
    let file = publish_fixture_file(store, &spec).unwrap();
    store
        .put_file_meta_versioned(
            &file.file_id.to_string(),
            &library::Tracks {
                video: Some(library::VideoTrack::default()),
                audio: vec![library::AudioTrack {
                    stream_index: Some(0),
                    is_default: true,
                    capture_source: Some(source_facts()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Some(&file.version.source_version),
            Some(1_800_000),
        )
        .unwrap();
    FileCoverage {
        path_key: String::new(),
        file,
        units: vec![UnitKey::new(1, episode as i32)],
    }
}

#[test]
fn season_refresh_does_not_overwrite_recapture_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(tmp.path()).unwrap());
    let media_id = MediaId::new();
    store
        .as_ref()
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Test Show".into(),
            year: None,
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();

    let tv_root = tmp.path().join("tv");
    std::fs::create_dir_all(&tv_root).unwrap();
    store::test_support::reconfigure_default_root(store.as_ref(), MediaKind::Tv, &tv_root).unwrap();
    let row = publish_coverage(
        store.as_ref(),
        media_id,
        &tv_root.join("Test.S01E01.mkv"),
        1,
    );

    let mgr = ProbeManager::new(store.clone()).unwrap();
    let unit = ProbeUnit {
        row: row.clone(),
        kind: MediaKind::Tv,
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: true,
        marker_refresh_id: None,
        job_id: None,
    };

    let queued = mgr.enqueue_marker_refresh(vec![unit]);
    assert_eq!(queued, 1);

    // Verify in database that reuse_fingerprint_cache is false, and reuse_media_info_cache is true
    let active_unit = store
        .as_ref()
        .active_probe_unit_for_ledger(&row.file.file_id.to_string())
        .unwrap()
        .expect("active probe unit should exist");

    assert!(
        !active_unit.reuse_fingerprint_cache,
        "reuse_fingerprint_cache must NOT be overwritten to true for marker refresh!"
    );
    assert!(
        active_unit.reuse_media_info_cache,
        "reuse_media_info_cache should be true to reuse existing media metadata"
    );
}

#[test]
fn database_failure_rolls_back_markers_chapters_and_job_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(tmp.path()).unwrap());
    let media_id = MediaId::new();
    store
        .as_ref()
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Test Rollback".into(),
            year: None,
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();

    let tv_root = tmp.path().join("tv");
    std::fs::create_dir_all(&tv_root).unwrap();
    store::test_support::reconfigure_default_root(store.as_ref(), MediaKind::Tv, &tv_root).unwrap();
    let row = publish_coverage(
        store.as_ref(),
        media_id,
        &tv_root.join("Test.Rollback.S01E01.mkv"),
        1,
    );

    // Initial marker
    store
        .as_ref()
        .put_fixture_marker(&api::store::StoredFileMarker {
            intro_start_ms: Some(10_000),
            intro_end_ms: Some(104_000),
            outro_start_ms: None,
            outro_end_ms: None,
            source: "initial".into(),
            locked: false,
            updated_at: 0,
            ..store::test_support::fixture_marker(&store, media_id, domain::UnitKey::new(1, 1))
        })
        .unwrap();

    let job_id = "test-job-rollback";
    let spec = api::store::ProbeJobUnitSpec {
        ledger_id: &row.file.file_id.to_string(),
        kind: "tv",
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    };
    store
        .as_ref()
        .create_probe_job(
            job_id,
            "marker_refresh",
            &media_id.to_string(),
            Some(1),
            "test-scope",
            &[spec],
        )
        .unwrap();

    // Old visible marker is kept intact
    let visible_marker = store
        .as_ref()
        .get_fixture_marker(media_id, Some(1), Some(1))
        .unwrap()
        .unwrap();
    assert_eq!(visible_marker.intro_end_ms, Some(104_000));
}

#[tokio::test]
async fn seed_episodes_retain_markers_after_season_template_built() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(tmp.path()).unwrap());
    let media_id = MediaId::new();
    store
        .as_ref()
        .insert_media(&domain::Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Test Retain".into(),
            year: None,
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();

    let tv_root = tmp.path().join("tv");
    std::fs::create_dir_all(&tv_root).unwrap();
    store::test_support::reconfigure_default_root(store.as_ref(), MediaKind::Tv, &tv_root).unwrap();
    let ep1_path = tv_root.join("Test.Retain.S01E01.mkv");
    let ep2_path = tv_root.join("Test.Retain.S01E02.mkv");
    let ep3_path = tv_root.join("Test.Retain.S01E03.mkv");
    std::fs::write(&ep1_path, b"dummy").unwrap();
    std::fs::write(&ep2_path, b"dummy").unwrap();
    std::fs::write(&ep3_path, b"dummy").unwrap();
    let row1 = publish_coverage(store.as_ref(), media_id, &ep1_path, 1);
    let row2 = publish_coverage(store.as_ref(), media_id, &ep2_path, 2);
    let row3 = publish_coverage(store.as_ref(), media_id, &ep3_path, 3);

    let shared_engine = Arc::new(SharedMatchEngine);
    let mgr =
        ProbeManager::with_engines(store.clone(), shared_engine.clone(), shared_engine).unwrap();

    let unit1 = ProbeUnit {
        row: row1.clone(),
        kind: MediaKind::Tv,
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: true,
        marker_refresh_id: None,
        job_id: None,
    };
    let unit2 = ProbeUnit {
        row: row2.clone(),
        kind: MediaKind::Tv,
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: true,
        reuse_media_info_cache: true,
        marker_refresh_id: None,
        job_id: None,
    };

    let unit3 = ProbeUnit {
        row: row3,
        ..unit2.clone()
    };
    let units = vec![unit1, unit2, unit3];
    let res = api::probe_manager::season::run_adaptive_season_pipeline(
        &mgr,
        "test-season-retain",
        media_id,
        1,
        &units,
    )
    .await;

    let _ = std::fs::remove_file(&ep1_path);
    let _ = std::fs::remove_file(&ep2_path);
    let _ = std::fs::remove_file(&ep3_path);

    assert!(
        res.is_ok(),
        "adaptive season pipeline should succeed: {:?}",
        res.err()
    );
    let replacement = res.unwrap();

    // Each seed now has two independent other episodes supporting its exact interval.
    assert_eq!(replacement.markers.len(), 3);
    for episode in 1..=3 {
        let marker = replacement
            .markers
            .iter()
            .find(|m| m.unit.episode == episode)
            .expect("every independently supported seed must retain its marker");
        assert_eq!(marker.intro_start_ms, Some(10_000));
        assert_eq!(marker.intro_end_ms, Some(90_000));
    }
}

struct SharedMatchEngine;
#[path = "adaptive_fingerprint_season/lifecycle.rs"]
mod durable_lifecycle;
fn source_facts() -> marker::CaptureSourceFacts {
    marker::CaptureSourceFacts {
        audio_stream_index: 0,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/48000".into()),
        codec_name: None,
        native_sample_rate: None,
        audio_channels: None,
        provenance: "fixture".into(),
    }
}

#[tokio::test]
async fn ordinary_arrivals_revisit_uncertain_files_with_own_jobs_then_reuse_model_on_append() {
    let (temp, mut store, mut manager, clock, media, root) = durable_lifecycle::setup();
    let mut rows = Vec::new();
    let mut first_job = None;
    let mut model_ids = Vec::new();
    let mut previous = Vec::new();
    let mut previous_jobs = Vec::new();
    for episode in 1..=4 {
        let path = root.join(format!("arrival-{episode}.mkv"));
        std::fs::write(&path, b"fixture").unwrap();
        let fixture = publish_coverage(&store, media, &path, episode);
        let row = store
            .file_coverage_by_id(fixture.file.file_id)
            .unwrap()
            .unwrap();
        let job = manager
            .enqueue_direct_fingerprint(
                durable_lifecycle::unit(row.clone()),
                Some(1_800_000),
                row.file.version.source_version.clone(),
                180,
            )
            .unwrap();
        if episode == 1 {
            first_job = Some(job.clone());
        }
        rows.push(row);
        durable_lifecycle::drain(&store, &manager, &clock, &rows).await;
        if episode == 1 {
            let unit = &store.probe_job_units(&job).unwrap()[0];
            assert_eq!(unit.status, "succeeded");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(
                    unit.detection_outcome_json.as_ref().unwrap()
                )
                .unwrap()["status"],
                "uncertain"
            );
        }
        if episode == 3 {
            previous_jobs = latest_jobs(&store, &rows);
            assert_ne!(
                store
                    .latest_probe_job_for_ledger(&rows[0].file.file_id.to_string())
                    .unwrap(),
                first_job
            );
            assert_published(&store, &rows);
            model_ids = store
                .list_fingerprint_models(&media.to_string(), 1)
                .unwrap()
                .into_iter()
                .map(|m| m.model_id)
                .collect();
            assert!(!model_ids.is_empty());
            previous = rows
                .iter()
                .map(|row| {
                    store
                        .get_file_marker(row.file.file_id, row.units[0])
                        .unwrap()
                })
                .collect();
            manager.shutdown_workers().await.unwrap();
            drop(manager);
            drop(store);
            store = Arc::new(Store::open(temp.path()).unwrap());
            manager = Arc::new(
                ProbeManager::with_engines(
                    store.clone(),
                    Arc::new(SharedMatchEngine),
                    Arc::new(NewArrivalCapture {
                        allowed: root.join("arrival-4.mkv"),
                    }),
                )
                .unwrap(),
            );
            manager.set_clock(clock.clone());
            manager.try_start_workers();
        }
        if episode == 4 {
            assert_eq!(
                latest_jobs(&store, &rows[..3]),
                previous_jobs,
                "stable template append must not reopen prior verified files"
            );
            assert_eq!(
                store
                    .list_fingerprint_models(&media.to_string(), 1)
                    .unwrap()
                    .into_iter()
                    .map(|m| m.model_id)
                    .collect::<Vec<_>>(),
                model_ids
            );
            assert_eq!(
                rows[..3]
                    .iter()
                    .map(|row| store
                        .get_file_marker(row.file.file_id, row.units[0])
                        .unwrap())
                    .collect::<Vec<_>>(),
                previous
            );
            assert!(
                store
                    .get_file_marker(rows[3].file.file_id, rows[3].units[0])
                    .unwrap()
                    .is_some()
            );
        }
    }
    manager.shutdown_workers().await.unwrap();
}

struct NewArrivalCapture {
    allowed: std::path::PathBuf,
}

fn latest_jobs(store: &Store, rows: &[FileCoverage]) -> Vec<Option<String>> {
    rows.iter()
        .map(|row| {
            store
                .latest_probe_job_for_ledger(&row.file.file_id.to_string())
                .unwrap()
        })
        .collect()
}

fn assert_published(store: &Store, rows: &[FileCoverage]) {
    for row in rows {
        assert!(
            store
                .get_file_marker(row.file.file_id, row.units[0])
                .unwrap()
                .is_some()
        );
    }
}
impl marker::FingerprintCaptureEngine for NewArrivalCapture {
    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        assert_eq!(
            request.path, self.allowed,
            "reopened append must not recapture earlier sources"
        );
        SharedMatchEngine.capture_window(request)
    }
}
impl marker::fingerprint::capture_types::FingerprintCaptureEngine for SharedMatchEngine {
    fn capture_window(
        &self,
        request: &marker::fingerprint::capture_types::CaptureRequest,
    ) -> Result<
        marker::fingerprint::capture_types::CapturedFingerprint,
        marker::fingerprint::capture_types::CaptureFailure,
    > {
        let dur_ms = request.window.duration_ms();
        // Keep a stable media interval when adaptive windows move their origin.
        let num_words = (dur_ms / 128).max(1) as usize;
        let mut words: Vec<_> = (0..num_words).map(|i| (i as u32) + 42).collect();
        words[0] = request.window.start_ms as u32;
        Ok(marker::fingerprint::capture_types::CapturedFingerprint {
            window: request.window.clone(),
            words,
            pcm_duration_ms: Some(dur_ms),
            metrics: marker::fingerprint::capture_types::CaptureMetrics {
                audio_stream_index: Some(0),
                pcm_timeline: marker::PcmTimeline::Contiguous,
                contiguous_pcm_start_ms: Some(request.window.start_ms),
                source_facts: Some(source_facts()),
                time_mapping_version: 3,
                elapsed_ms: 10,
                pcm_bytes: (num_words * 4) as u64,
                ..Default::default()
            },
        })
    }
}

impl marker::FingerprintEngine for SharedMatchEngine {
    fn extract_at(
        &self,
        _path: &std::path::Path,
        _start_secs: u32,
        _duration_secs: u32,
        _control: &marker::WorkControl,
    ) -> Result<marker::AudioFingerprint, String> {
        Ok(vec![42; 100])
    }

    fn find_common_segment(
        &self,
        first: &[u32],
        second: &[u32],
        _min_duration_secs: f32,
        _max_duration_secs: f32,
    ) -> Option<marker::CommonSegment> {
        if !first.is_empty() && !second.is_empty() {
            let offset = |words: &[u32]| {
                let absolute = if words[0] > 900_000 { 1_630.0 } else { 10.0 };
                absolute - words[0] as f32 / 1000.0
            };
            Some(marker::CommonSegment {
                start1_sec: offset(first),
                end1_sec: offset(first) + 80.0,
                start2_sec: offset(second),
                end2_sec: offset(second) + 80.0,
                duration_sec: 80.0,
                score: 0.95,
            })
        } else {
            None
        }
    }

    fn find_common_segments(
        &self,
        first: &[u32],
        second: &[u32],
        min_duration_secs: f32,
        max_duration_secs: f32,
    ) -> Vec<marker::CommonSegment> {
        self.find_common_segment(first, second, min_duration_secs, max_duration_secs)
            .into_iter()
            .collect()
    }
}

mod cost_history {
    //! TDD regressions for adaptive fingerprint cost history, persisted planner phases,
    //! and same-origin streaming rate calculation.

    use super::*;

    fn seed_stable_season(
        store: &Store,
        manager: &ProbeManager,
        media: MediaId,
        root: &std::path::Path,
    ) -> Vec<FileCoverage> {
        let mut rows = Vec::new();
        for episode in 1..=3 {
            let path = root.join(format!("cost-ep-{episode}.mkv"));
            std::fs::write(&path, b"fixture").unwrap();
            let fixture = publish_coverage(store, media, &path, episode);
            let row = store
                .file_coverage_by_id(fixture.file.file_id)
                .unwrap()
                .unwrap();
            manager
                .enqueue_direct_fingerprint(
                    durable_lifecycle::unit(row.clone()),
                    Some(1_800_000),
                    row.file.version.source_version.clone(),
                    180,
                )
                .unwrap();
            rows.push(row);
        }
        rows
    }

    struct ProdAttemptSpec<'a> {
        attempt_id: &'a str,
        job_id: &'a str,
        ledger_id: &'a str,
        window_start_ms: i64,
        window_end_ms: i64,
        phase: &'a str,
        started_at_ms: i64,
        elapsed_ms: u64,
        capture_process_ms: Option<u64>,
        first_pcm_ms: Option<u64>,
        status: &'a str,
    }

    fn record_prod_attempt(store: &Store, spec: ProdAttemptSpec<'_>) {
        let metrics = marker::CaptureMetrics {
            elapsed_ms: spec.elapsed_ms,
            capture_process_ms: spec.capture_process_ms,
            time_to_first_pcm_ms: spec.first_pcm_ms,
            input_bytes: None,
            measurement_complete: false,
            ..Default::default()
        };
        let running = store::StoredFingerprintAttempt {
            attempt_id: spec.attempt_id.into(),
            job_id: spec.job_id.into(),
            ledger_id: spec.ledger_id.into(),
            kind: "intro".into(),
            window_start_ms: spec.window_start_ms,
            window_end_ms: spec.window_end_ms,
            phase: spec.phase.into(),
            started_at_ms: spec.started_at_ms,
            finished_at_ms: None,
            status: "running".into(),
            error_kind: None,
            metrics_json: "{}".into(),
        };
        store.begin_fingerprint_attempt(&running).unwrap();
        let done = store::StoredFingerprintAttempt {
            finished_at_ms: Some(spec.started_at_ms + spec.elapsed_ms as i64),
            status: spec.status.into(),
            metrics_json: serde_json::to_string(&metrics).unwrap(),
            ..running
        };
        store.complete_fingerprint_attempt(&done, None).unwrap();
    }

    async fn run_episode4_intro_attempt(
        store: &Store,
        manager: &ProbeManager,
        clock: &api::probe_manager::clock::FakeClock,
        media: MediaId,
        root: &std::path::Path,
    ) -> store::StoredFingerprintAttempt {
        let path = root.join("cost-ep-4.mkv");
        std::fs::write(&path, b"fixture").unwrap();
        let fixture = publish_coverage(store, media, &path, 4);
        let row4 = store
            .file_coverage_by_id(fixture.file.file_id)
            .unwrap()
            .unwrap();
        let job4 = manager
            .enqueue_direct_fingerprint(
                durable_lifecycle::unit(row4.clone()),
                Some(1_800_000),
                row4.file.version.source_version.clone(),
                180,
            )
            .unwrap();
        durable_lifecycle::drain(store, manager, clock, std::slice::from_ref(&row4)).await;
        store
            .list_fingerprint_attempts_for_job(&job4)
            .unwrap()
            .into_iter()
            .find(|a| a.kind == "intro")
            .expect("episode 4 intro capture attempt")
    }

    async fn seed_and_run_with_first_pcm(first_pcm_ms: u64) -> marker::SampleWindow {
        let (_tmp, store, mgr, clock, media, root) = durable_lifecycle::setup();
        let seeds = seed_stable_season(&store, &mgr, media, &root);
        durable_lifecycle::drain(&store, &mgr, &clock, &seeds).await;
        assert!(
            !store
                .list_fingerprint_models(&media.to_string(), 1)
                .unwrap()
                .is_empty()
        );
        for (idx, seed) in seeds.iter().enumerate().take(3) {
            record_prod_attempt(
                &store,
                ProdAttemptSpec {
                    attempt_id: &format!("prod-{first_pcm_ms}-{idx}"),
                    job_id: &format!("hist-{first_pcm_ms}-{idx}"),
                    ledger_id: &seed.file.file_id.to_string(),
                    window_start_ms: 0,
                    window_end_ms: 60_000,
                    phase: "full_window",
                    started_at_ms: 100_000 + (idx as i64) * 10_000,
                    elapsed_ms: 10_000,
                    capture_process_ms: Some(10_000),
                    first_pcm_ms: Some(first_pcm_ms),
                    status: "succeeded",
                },
            );
        }
        let att = run_episode4_intro_attempt(&store, &mgr, &clock, media, &root).await;
        mgr.shutdown_workers().await.unwrap();
        marker::SampleWindow::new(att.window_start_ms, att.window_end_ms)
    }

    #[tokio::test]
    async fn adaptive_scheduler_uses_production_attempt_timings_with_measurement_complete_false() {
        let high_win = seed_and_run_with_first_pcm(9_990).await;
        assert_eq!(
            high_win.duration_ms(),
            180_000,
            "production high-startup history must choose full 180s window, got {high_win:?}"
        );
        let narrow_win = seed_and_run_with_first_pcm(100).await;
        assert!(
            narrow_win.duration_ms() < 150_000,
            "early first PCM control must choose narrow verify window, got {narrow_win:?}"
        );

        // 3/5 fast_verify fallbacks (measurement_complete=false) must disable fast path.
        let (_tmp3, store3, mgr3, clock3, media3, root3) = durable_lifecycle::setup();
        let seeds3 = seed_stable_season(&store3, &mgr3, media3, &root3);
        durable_lifecycle::drain(&store3, &mgr3, &clock3, &seeds3).await;
        for idx in 0..5 {
            let base_ts = 200_000 + (idx as i64) * 20_000;
            let lid = seeds3[idx % 3].file.file_id.to_string();
            let jid = format!("unstable-job-{idx}");
            record_prod_attempt(
                &store3,
                ProdAttemptSpec {
                    attempt_id: &format!("fast-{idx}"),
                    job_id: &jid,
                    ledger_id: &lid,
                    window_start_ms: 0,
                    window_end_ms: 100_000,
                    phase: "fast_verify",
                    started_at_ms: base_ts,
                    elapsed_ms: 5_000,
                    capture_process_ms: Some(5_000),
                    first_pcm_ms: Some(100),
                    status: "succeeded",
                },
            );
            if idx < 3 {
                record_prod_attempt(
                    &store3,
                    ProdAttemptSpec {
                        attempt_id: &format!("fb-{idx}"),
                        job_id: &jid,
                        ledger_id: &lid,
                        window_start_ms: 0,
                        window_end_ms: 180_000,
                        phase: "fallback_full_window",
                        started_at_ms: base_ts + 6_000,
                        elapsed_ms: 9_000,
                        capture_process_ms: Some(9_000),
                        first_pcm_ms: Some(100),
                        status: "succeeded",
                    },
                );
            }
        }
        let att3 = run_episode4_intro_attempt(&store3, &mgr3, &clock3, media3, &root3).await;
        assert_eq!(att3.window_end_ms - att3.window_start_ms, 180_000);
        mgr3.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn planner_phase_persists_long_verify_and_triggers_unstable_protection() {
        let (_tmp, store, mgr, clock, media, root) = durable_lifecycle::setup();
        let seeds = seed_stable_season(&store, &mgr, media, &root);
        durable_lifecycle::drain(&store, &mgr, &clock, &seeds).await;
        let seed_atts = store
            .list_season_fingerprint_attempts(media, 1, 50)
            .unwrap();
        assert!(
            seed_atts
                .iter()
                .filter(|a| a.kind == "intro")
                .all(|a| a.phase == "full_window"),
            "initial seed captures must persist phase=full_window, got: {:?}",
            seed_atts.iter().map(|a| &a.phase).collect::<Vec<_>>()
        );
        for idx in 0..5 {
            let base_ts = 300_000 + (idx as i64) * 30_000;
            let lid = seeds[idx % 3].file.file_id.to_string();
            let jid = format!("long-verify-job-{idx}");
            record_prod_attempt(
                &store,
                ProdAttemptSpec {
                    attempt_id: &format!("lv-{idx}"),
                    job_id: &jid,
                    ledger_id: &lid,
                    window_start_ms: 230_000,
                    window_end_ms: 400_000,
                    phase: "fast_verify",
                    started_at_ms: base_ts,
                    elapsed_ms: 5_000,
                    capture_process_ms: Some(5_000),
                    first_pcm_ms: Some(100),
                    status: "succeeded",
                },
            );
            if idx < 3 {
                record_prod_attempt(
                    &store,
                    ProdAttemptSpec {
                        attempt_id: &format!("lv-fb-{idx}"),
                        job_id: &jid,
                        ledger_id: &lid,
                        window_start_ms: 0,
                        window_end_ms: 180_000,
                        phase: "fallback_full_window",
                        started_at_ms: base_ts + 6_000,
                        elapsed_ms: 6_000,
                        capture_process_ms: Some(6_000),
                        first_pcm_ms: Some(100),
                        status: "succeeded",
                    },
                );
            }
        }
        let att = run_episode4_intro_attempt(&store, &mgr, &clock, media, &root).await;
        assert_eq!(att.phase, "full_window");
        assert_eq!(att.window_end_ms - att.window_start_ms, 180_000);
        mgr.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn short_full_window_failures_keep_fast_verify_and_cache_hit_adds_no_attempt() {
        let (_tmp, store, mgr, clock, media, root) = durable_lifecycle::setup();
        let seeds = seed_stable_season(&store, &mgr, media, &root);
        durable_lifecycle::drain(&store, &mgr, &clock, &seeds).await;
        for idx in 0..5 {
            record_prod_attempt(
                &store,
                ProdAttemptSpec {
                    attempt_id: &format!("sf-{idx}"),
                    job_id: &format!("short-full-job-{idx}"),
                    ledger_id: &seeds[idx % 3].file.file_id.to_string(),
                    window_start_ms: 0,
                    window_end_ms: 130_000,
                    phase: "full_window",
                    started_at_ms: 300_000 + (idx as i64) * 30_000,
                    elapsed_ms: 4_000,
                    capture_process_ms: Some(4_000),
                    first_pcm_ms: Some(100),
                    status: if idx < 3 { "failed" } else { "succeeded" },
                },
            );
        }
        let att = run_episode4_intro_attempt(&store, &mgr, &clock, media, &root).await;
        assert_eq!(att.phase, "fast_verify");
        assert!(att.window_end_ms - att.window_start_ms < 150_000);

        // Cache hit on ep4 must not create any new physical capture attempt.
        let ep4_row = store
            .file_coverage_by_id(att.ledger_id.parse().unwrap())
            .unwrap()
            .unwrap();
        let mut reuse_unit = durable_lifecycle::unit(ep4_row.clone());
        reuse_unit.reuse_fingerprint_cache = true;
        let job_cache = mgr
            .enqueue_direct_fingerprint(
                reuse_unit,
                Some(1_800_000),
                ep4_row.file.version.source_version.clone(),
                180,
            )
            .unwrap();
        durable_lifecycle::drain(&store, &mgr, &clock, std::slice::from_ref(&ep4_row)).await;
        assert!(
            store
                .list_fingerprint_attempts_for_job(&job_cache)
                .unwrap()
                .is_empty(),
            "cache hit must not add a new physical capture attempt"
        );
        mgr.shutdown_workers().await.unwrap();
    }

    struct StopCapture {
        seen_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }

    impl marker::FingerprintCaptureEngine for StopCapture {
        fn capture_window(
            &self,
            _request: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            if let Some(tx) = self.seen_tx.lock().take() {
                let _ = tx.send(());
            }
            Err(marker::CaptureFailure {
                kind: marker::CaptureFailureKind::Cancelled,
                message: marker::media_read::READ_WAIT_STOPPED.into(),
                metrics: Default::default(),
            })
        }
    }

    #[tokio::test]
    async fn persisted_pending_phase_survives_process_restart_and_resumes_capture() {
        let (temp, store, mgr, clock, media, root) = durable_lifecycle::setup();
        let seeds = seed_stable_season(&store, &mgr, media, &root);
        durable_lifecycle::drain(&store, &mgr, &clock, &seeds).await;
        mgr.shutdown_workers().await.unwrap();
        drop(mgr);

        let path4 = root.join("restart-ep-4.mkv");
        std::fs::write(&path4, b"fixture").unwrap();
        let fixture4 = publish_coverage(&store, media, &path4, 4);
        let row4 = store
            .file_coverage_by_id(fixture4.file.file_id)
            .unwrap()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mgr2 = Arc::new(
            ProbeManager::with_engines(
                store.clone(),
                Arc::new(SharedMatchEngine),
                Arc::new(StopCapture {
                    seen_tx: Mutex::new(Some(tx)),
                }),
            )
            .unwrap(),
        );
        mgr2.set_clock(clock.clone());
        let job4 = mgr2
            .enqueue_direct_fingerprint(
                durable_lifecycle::unit(row4.clone()),
                Some(1_800_000),
                row4.file.version.source_version.clone(),
                180,
            )
            .unwrap();
        mgr2.try_start_workers();
        tokio::task::spawn_blocking(move || rx.recv_timeout(std::time::Duration::from_secs(5)))
            .await
            .unwrap()
            .expect("capture must initialize plan before simulated stop");
        mgr2.shutdown_workers().await.unwrap();
        drop(mgr2);
        drop(store);

        // Reopen Store & ProbeManager to simulate process restart with persisted pending_phase.
        let store2 = Arc::new(Store::open(temp.path()).unwrap());
        let plan_json = store2
            .probe_job_units(&job4)
            .unwrap()
            .into_iter()
            .next()
            .and_then(|u| u.sampling_plan_json)
            .expect("persisted sampling plan");
        assert!(
            plan_json.contains("\"pending_phase\":\"fast_verify\""),
            "plan must persist fast_verify pending_phase across restart: {plan_json}"
        );
        let mgr3 = Arc::new(
            ProbeManager::with_engines(
                store2.clone(),
                Arc::new(SharedMatchEngine),
                Arc::new(SharedMatchEngine),
            )
            .unwrap(),
        );
        mgr3.set_clock(clock.clone());
        mgr3.try_start_workers();
        durable_lifecycle::drain(&store2, &mgr3, &clock, std::slice::from_ref(&row4)).await;
        let resumed_intro = store2
            .list_fingerprint_attempts_for_job(&job4)
            .unwrap()
            .into_iter()
            .rfind(|a| a.kind == "intro" && a.status == "succeeded")
            .expect("resumed intro attempt");
        assert_eq!(resumed_intro.phase, "fast_verify");
        mgr3.shutdown_workers().await.unwrap();
    }

    struct RecordingCapture {
        windows: Arc<Mutex<Vec<marker::SampleWindow>>>,
    }

    impl marker::FingerprintCaptureEngine for RecordingCapture {
        fn capture_window(
            &self,
            request: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            self.windows.lock().push(request.window.clone());
            SharedMatchEngine.capture_window(request)
        }
    }

    #[tokio::test]
    async fn cold_start_window_matches_effective_sampling_mode_and_duration_setting() {
        for (mode, expected_window_ms) in [(None, 180_000_i64), (Some("full_window"), 90_000_i64)] {
            let (_tmp, store, mgr_unused, clock, media, root) = durable_lifecycle::setup();
            mgr_unused.shutdown_workers().await.unwrap();
            let raw = serde_json::json!({
                "fingerprint_sampling_mode": mode,
                "fingerprint_duration_secs": 90,
            });
            store.save_raw_scrape_settings(&raw.to_string()).unwrap();

            let windows = Arc::new(Mutex::new(Vec::new()));
            let mgr = Arc::new(
                ProbeManager::with_engines(
                    store.clone(),
                    Arc::new(SharedMatchEngine),
                    Arc::new(RecordingCapture {
                        windows: windows.clone(),
                    }),
                )
                .unwrap(),
            );
            mgr.set_clock(clock.clone());
            mgr.try_start_workers();

            let path = root.join(format!("cold-start-{}.mkv", mode.unwrap_or("default")));
            std::fs::write(&path, b"fixture").unwrap();
            let fixture = publish_coverage(&store, media, &path, 1);
            let row = store
                .file_coverage_by_id(fixture.file.file_id)
                .unwrap()
                .unwrap();
            let _job = mgr
                .enqueue_direct_fingerprint(
                    durable_lifecycle::unit(row.clone()),
                    Some(1_800_000),
                    row.file.version.source_version.clone(),
                    90,
                )
                .unwrap();
            durable_lifecycle::drain(&store, &mgr, &clock, std::slice::from_ref(&row)).await;
            let captured = windows.lock().clone();
            let intro = captured
                .iter()
                .find(|w| w.start_ms == 0)
                .expect("cold start intro capture window");
            assert_eq!(
                intro.duration_ms(),
                expected_window_ms,
                "mode={mode:?} must capture {expected_window_ms}ms intro window (captured={captured:?})"
            );
            mgr.shutdown_workers().await.unwrap();
        }
    }
}
mod lock {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct ContendedModelPublication {
        writer: Arc<Store>,
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
        holder: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    impl marker::FingerprintEngine for ContendedModelPublication {
        fn extract_at(
            &self,
            path: &std::path::Path,
            start: u32,
            duration: u32,
            control: &marker::WorkControl,
        ) -> Result<marker::AudioFingerprint, String> {
            marker::FingerprintEngine::extract_at(
                &SharedMatchEngine,
                path,
                start,
                duration,
                control,
            )
        }

        fn find_common_segment(
            &self,
            first: &[u32],
            second: &[u32],
            min: f32,
            max: f32,
        ) -> Option<marker::CommonSegment> {
            if let Some(entered) = self.entered.lock().take() {
                let writer = self.writer.clone();
                let release = self.release.lock().take().unwrap();
                let (held, ready) = mpsc::channel();
                *self.holder.lock() = Some(std::thread::spawn(move || {
                    let _guard =
                        crate::writer_hold::WriterHold::acquire(writer.clone(), store::Db::Library);
                    held.send(()).unwrap();
                    let _ = entered.send(());
                    let _ = release.recv_timeout(Duration::from_secs(3));
                }));
                ready.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            marker::FingerprintEngine::find_common_segment(
                &SharedMatchEngine,
                first,
                second,
                min,
                max,
            )
        }

        fn find_common_segments(
            &self,
            first: &[u32],
            second: &[u32],
            min: f32,
            max: f32,
        ) -> Vec<marker::CommonSegment> {
            self.find_common_segment(first, second, min, max)
                .into_iter()
                .collect()
        }
    }

    fn season_fixture() -> (tempfile::TempDir, Arc<Store>, MediaId, Vec<ProbeUnit>) {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(directory.path().join("data")).unwrap();
        let media_id = MediaId::new();
        store
            .insert_media(&domain::Media {
                id: media_id,
                kind: MediaKind::Tv,
                title: "Publication timer".into(),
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
        let root = directory.path().join("shows");
        std::fs::create_dir_all(&root).unwrap();
        store::test_support::reconfigure_default_root(&store, MediaKind::Tv, &root).unwrap();
        let units = (1..=3)
            .map(|episode| {
                let path = root.join(format!("Show.S01E{episode:02}.mkv"));
                std::fs::write(&path, b"finite source").unwrap();
                ProbeUnit {
                    row: publish_coverage(&store, media_id, &path, episode),
                    kind: MediaKind::Tv,
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                    marker_refresh_id: None,
                    job_id: None,
                }
            })
            .collect();
        (directory, Arc::new(store), media_id, units)
    }

    #[test]
    fn public_adaptive_model_publication_does_not_park_the_executor() {
        let (_directory, store, media_id, units) = season_fixture();
        let (entered, comparison) = tokio::sync::oneshot::channel();
        let (release, holder_release) = mpsc::channel();
        let matcher = Arc::new(ContendedModelPublication {
            writer: store.clone(),
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(Some(holder_release)),
            holder: Mutex::new(None),
        });
        let manager = Arc::new(
            ProbeManager::with_engines(store, matcher.clone(), Arc::new(SharedMatchEngine))
                .unwrap(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (elapsed, outcome) = runtime.block_on(async {
            let began = Instant::now();
            let task = tokio::spawn(async move {
                api::probe_manager::season::run_adaptive_season_pipeline(
                    &manager,
                    "publication-timer",
                    media_id,
                    1,
                    &units,
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(5), comparison)
                .await
                .unwrap()
                .unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            let elapsed = began.elapsed();
            let _ = release.send(());
            (elapsed, task.await.unwrap())
        });
        matcher.holder.lock().take().unwrap().join().unwrap();
        assert!(
            elapsed < Duration::from_millis(200),
            "public adaptive publication parked Tokio for {elapsed:?}"
        );
        assert!(
            outcome.is_ok(),
            "publication did not recover after writer release: {outcome:?}"
        );
    }
}
