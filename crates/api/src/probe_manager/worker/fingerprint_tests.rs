use super::*;
use crate::probe_manager::ProbeUnit;
use parking_lot::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[path = "fingerprint_pause_tests.rs"]
mod pause;

fn fixture() -> (tempfile::TempDir, Arc<crate::Store>, ProbeUnit) {
    let directory = tempfile::tempdir().unwrap();
    let store = crate::Store::open(directory.path().join("data")).unwrap();
    let root = directory.path().join("shows");
    std::fs::create_dir_all(&root).unwrap();
    let library = store
        .create_library(
            domain::MediaKind::Tv,
            "Shows",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    store
        .set_library_intro_settings(&library.id, true, true)
        .unwrap();
    let media = domain::Media {
        id: domain::MediaId::new(),
        kind: domain::MediaKind::Tv,
        title: "Show".into(),
        year: None,
        original_title: None,
        aliases: vec![],
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    let path = root.join("Show.S01E01.mkv");
    std::fs::write(&path, b"fixture").unwrap();
    let row = crate::probe_manager::test_support::coverage(
        media.id,
        path.to_str().unwrap(),
        Some(1),
        Some(1),
    );
    let row = crate::probe_manager::test_support::publish(&store, &row);
    let unit = ProbeUnit {
        row,
        kind: domain::MediaKind::Tv,
        force_fingerprint: true,
        reuse_fingerprint_cache: false,
        overwrite_markers: false,
        reuse_media_info_cache: false,
        marker_refresh_id: None,
        job_id: None,
    };
    (directory, Arc::new(store), unit)
}

struct ContendedPublication {
    store: Arc<crate::Store>,
    source: marker::CaptureSourceFacts,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    holder: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ContendedPublication {
    fn hold_writer(&self) {
        let store = self.store.clone();
        let entered = self.entered.lock().take().unwrap();
        let (held, ready) = mpsc::channel();
        *self.holder.lock() = Some(std::thread::spawn(move || {
            store
                .with_writer(store::Db::Library, |_| {
                    held.send(()).unwrap();
                    let _ = entered.send(());
                    std::thread::sleep(Duration::from_millis(500));
                    Ok(())
                })
                .unwrap();
        }));
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}

impl marker::FingerprintEngine for ContendedPublication {
    fn extract_at(
        &self,
        _: &std::path::Path,
        _: u32,
        _: u32,
        _control: &marker::WorkControl,
    ) -> Result<Vec<u32>, String> {
        self.hold_writer();
        Ok(vec![1, 2, 3])
    }

    fn find_common_segment(
        &self,
        _: &[u32],
        _: &[u32],
        _: f32,
        _: f32,
    ) -> Option<marker::CommonSegment> {
        None
    }
}

impl marker::FingerprintCaptureEngine for ContendedPublication {
    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        self.hold_writer();
        Ok(marker::CapturedFingerprint {
            pcm_duration_ms: Some(request.window.duration_ms()),
            window: request.window.clone(),
            words: vec![1, 2, 3],
            metrics: marker::CaptureMetrics {
                time_mapping_version: 3,
                pcm_frame_ms: 20,
                ffmpeg_exit_code: Some(0),
                audio_stream_index: Some(self.source.audio_stream_index),
                source_facts: Some(self.source.clone()),
                pcm_timeline: marker::PcmTimeline::Contiguous,
                contiguous_pcm_start_ms: Some(request.window.start_ms),
                ..Default::default()
            },
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn fingerprint_publication_contention_does_not_park_the_executor() {
    let (_directory, store, unit) = fixture();
    store
        .as_ref()
        .save_raw_scrape_settings(r#"{"fingerprint_sampling_mode":"full_window"}"#)
        .unwrap();
    let source = marker::CaptureSourceFacts {
        audio_stream_index: 0,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/16000".into()),
        codec_name: Some("aac".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(2),
        provenance: "fixture".into(),
    };
    store
        .as_ref()
        .put_file_meta_versioned(
            &unit.row.file.file_id.to_string(),
            &library::Tracks {
                video: Some(Default::default()),
                audio: vec![library::AudioTrack {
                    stream_index: Some(0),
                    is_default: true,
                    capture_source: Some(source.clone()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Some(&unit.row.file.version.source_version),
            Some(1_000),
        )
        .unwrap();
    let (entered, capture) = tokio::sync::oneshot::channel();
    let engine = Arc::new(ContendedPublication {
        store: store.clone(),
        source,
        entered: Mutex::new(Some(entered)),
        holder: Mutex::new(None),
    });
    let manager = Arc::new(
        ProbeManager::with_engines(store.clone(), engine.clone(), engine.clone()).unwrap(),
    );
    let file_id = unit.row.file.file_id;
    let work = probe::FingerprintWork {
        source_version: unit.row.file.version.source_version.clone(),
        unit,
        media_duration_ms: Some(1_000),
        duration_secs: 180,
        start_job: false,
    };
    let started = Instant::now();
    let worker = manager.clone();
    let task = tokio::spawn(async move { process_fingerprint(&worker, work).await });
    tokio::time::timeout(Duration::from_secs(2), capture)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let timer_elapsed = started.elapsed();
    let available_fp_during_publication = manager.fingerprint_work.available_permits();
    let available_dispatch_during_publication = manager.dispatch_work.available_permits();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    engine.holder.lock().take().unwrap().join().unwrap();
    assert!(
        store
            .as_ref()
            .get_fingerprint_cache(&file_id.to_string())
            .unwrap()
            .is_some()
    );
    assert_eq!(
        available_fp_during_publication,
        crate::probe_settings::MAX_FINGERPRINT_WORKERS - 1,
        "the pipeline must own its fingerprint blocking permit through publication"
    );
    assert_eq!(
        available_dispatch_during_publication, 12,
        "fingerprint pipeline must not consume dispatch_work permits"
    );
    assert_eq!(
        manager.fingerprint_work.available_permits(),
        crate::probe_settings::MAX_FINGERPRINT_WORKERS
    );
    assert_eq!(manager.dispatch_work.available_permits(), 12);
    assert!(
        timer_elapsed < Duration::from_millis(200),
        "fingerprint publication parked current-thread runtime for {timer_elapsed:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn saturated_fingerprint_work_does_not_starve_dispatch_step() {
    let (_directory, store, _unit) = fixture();
    let manager = Arc::new(ProbeManager::new(store).unwrap());
    let held: Vec<_> = (0..crate::probe_settings::MAX_FINGERPRINT_WORKERS)
        .map(|_| manager.fingerprint_work.try_reserve().unwrap())
        .collect();
    assert_eq!(manager.fingerprint_work.available_permits(), 0);
    let result = tokio::time::timeout(
        Duration::from_millis(200),
        super::super::step(&manager, |_| 7usize),
    )
    .await
    .expect("short dispatch_work step must not block on saturated fingerprint_work")
    .unwrap();
    assert_eq!(result, 7);
    drop(held);
    assert_eq!(
        manager.fingerprint_work.available_permits(),
        crate::probe_settings::MAX_FINGERPRINT_WORKERS
    );
}

struct HandoffMismatchCapture {
    db_path: std::path::PathBuf,
    calls: std::sync::atomic::AtomicUsize,
}

impl marker::FingerprintEngine for HandoffMismatchCapture {
    fn extract_at(
        &self,
        _: &std::path::Path,
        _: u32,
        _: u32,
        _: &marker::WorkControl,
    ) -> Result<Vec<u32>, String> {
        Ok(vec![1, 2, 3])
    }
    fn find_common_segment(
        &self,
        _: &[u32],
        _: &[u32],
        _: f32,
        _: f32,
    ) -> Option<marker::CommonSegment> {
        None
    }
}

impl marker::FingerprintCaptureEngine for HandoffMismatchCapture {
    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.execute("UPDATE probe_job_units SET sampling_plan_json = NULL", [])
            .unwrap();
        Ok(marker::CapturedFingerprint {
            window: request.window.clone(),
            words: vec![1, 2, 3],
            pcm_duration_ms: Some(request.window.duration_ms()),
            metrics: marker::CaptureMetrics::default(),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn analysis_handoff_permanent_mismatch_terminates_unit_without_requeue() {
    let (directory, store, unit) = fixture();
    store
        .as_ref()
        .save_raw_scrape_settings(r#"{"fingerprint_sampling_mode":"full_window"}"#)
        .unwrap();
    store
        .as_ref()
        .put_file_meta_versioned(
            &unit.row.file.file_id.to_string(),
            &library::Tracks {
                video: Some(Default::default()),
                audio: vec![library::AudioTrack {
                    stream_index: Some(0),
                    codec: Some("aac".into()),
                    channels: Some(2),
                    is_default: true,
                    capture_source: Some(marker::CaptureSourceFacts {
                        audio_stream_index: 0,
                        format_start_time_us: Some(0),
                        stream_start_pts: Some(0),
                        stream_time_base: Some("1/16000".into()),
                        codec_name: Some("aac".into()),
                        native_sample_rate: Some(48_000),
                        audio_channels: Some(2),
                        provenance: "fixture".into(),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Some(&unit.row.file.version.source_version),
            Some(120_000),
        )
        .unwrap();
    let engine = Arc::new(HandoffMismatchCapture {
        db_path: directory.path().join("data/library.db"),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let manager = Arc::new(
        ProbeManager::with_engines(store.clone(), engine.clone(), engine.clone()).unwrap(),
    );
    assert!(manager.try_start_workers());
    let job_id = manager
        .enqueue_direct_fingerprint(
            unit.clone(),
            Some(120_000),
            unit.row.file.version.source_version.clone(),
            180,
        )
        .expect("direct fingerprint job");

    let job = tokio::time::timeout(Duration::from_millis(700), async {
        loop {
            let job = store.as_ref().get_probe_job(&job_id).unwrap().unwrap();
            if !job.is_active() {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("permanent analysis handoff mismatch must terminate instead of infinite retry");

    assert_eq!(job.status, "failed");
    assert_eq!(
        engine.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "permanent handoff mismatch must not re-capture"
    );
    manager.shutdown_workers().await.unwrap();
}

struct CountingEngine {
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    calls: std::sync::atomic::AtomicUsize,
}

impl marker::FingerprintEngine for CountingEngine {
    fn extract_at(
        &self,
        _: &std::path::Path,
        _: u32,
        _: u32,
        _: &marker::WorkControl,
    ) -> Result<Vec<u32>, String> {
        unreachable!()
    }
    fn find_common_segment(
        &self,
        _: &[u32],
        _: &[u32],
        _: f32,
        _: f32,
    ) -> Option<marker::CommonSegment> {
        None
    }
}

impl marker::FingerprintCaptureEngine for CountingEngine {
    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        let now = self
            .active
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.peak
            .fetch_max(now, std::sync::atomic::Ordering::SeqCst);
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        self.active
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        Ok(marker::CapturedFingerprint {
            window: request.window.clone(),
            words: vec![1, 2, 3, 4],
            pcm_duration_ms: Some(request.window.duration_ms()),
            metrics: marker::CaptureMetrics::default(),
        })
    }
}

fn sibling_unit(store: &Arc<crate::Store>, base: &ProbeUnit, ep: u32) -> ProbeUnit {
    let p = base
        .row
        .file
        .path
        .parent()
        .unwrap()
        .join(format!("Show.S01E{ep:02}.mkv"));
    std::fs::write(&p, b"fixture").unwrap();
    let row = crate::probe_manager::test_support::publish(
        store,
        &crate::probe_manager::test_support::coverage(
            base.row.file.media_id,
            p.to_str().unwrap(),
            Some(1),
            Some(ep),
        ),
    );
    ProbeUnit {
        row,
        job_id: None,
        reuse_media_info_cache: true,
        ..base.clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispatcher_respects_pause_exempt_dynamic_decrease_shutdown_and_restart() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (_directory, store, unit1) = fixture();
    store
        .as_ref()
        .save_raw_scrape_settings(r#"{"fingerprint_sampling_mode":"full_window"}"#)
        .unwrap();
    let units = [
        unit1.clone(),
        sibling_unit(&store, &unit1, 2),
        sibling_unit(&store, &unit1, 3),
    ];
    let engine = Arc::new(CountingEngine {
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
    });
    let manager = Arc::new(
        ProbeManager::with_engines(store.clone(), engine.clone(), engine.clone()).unwrap(),
    );
    manager.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
        workers: 1,
        paused: true,
    });
    let job_a = manager
        .enqueue_direct_fingerprint(
            units[0].clone(),
            Some(120_000),
            units[0].row.file.version.source_version.clone(),
            180,
        )
        .unwrap();
    let job_b = manager
        .enqueue_direct_fingerprint(
            units[1].clone(),
            Some(120_000),
            units[1].row.file.version.source_version.clone(),
            180,
        )
        .unwrap();
    assert!(manager.try_start_workers());
    assert!(manager.enqueue_force(units[2].clone()));
    tokio::time::timeout(Duration::from_secs(2), async {
        while engine.calls.load(Ordering::SeqCst) < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("exempt unit must execute while fingerprint queue is paused");
    assert!(
        store
            .as_ref()
            .get_probe_job(&job_a)
            .unwrap()
            .unwrap()
            .is_active()
    );
    assert!(
        store
            .as_ref()
            .get_probe_job(&job_b)
            .unwrap()
            .unwrap()
            .is_active()
    );

    manager.shutdown_workers().await.unwrap();
    let restarted = Arc::new(
        ProbeManager::with_engines(store.clone(), engine.clone(), engine.clone()).unwrap(),
    );
    restarted.publish_fingerprint_settings(crate::probe_settings::FingerprintProbeSettings {
        workers: 1,
        paused: false,
    });
    assert!(restarted.try_start_workers());
    tokio::time::timeout(Duration::from_secs(4), async {
        while store
            .as_ref()
            .get_probe_job(&job_a)
            .unwrap()
            .unwrap()
            .is_active()
            || store
                .as_ref()
                .get_probe_job(&job_b)
                .unwrap()
                .unwrap()
                .is_active()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restarted manager must drain paused durable units without dropping work");
    assert_eq!(engine.peak.load(Ordering::SeqCst), 1);
    restarted.shutdown_workers().await.unwrap();
}
