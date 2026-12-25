#[path = "probe_retry_support.rs"]
mod support;
use api::ScrapeStoreExt;
use api::probe_manager::clock::ProbeClock;
use api::probe_manager::{ProbeManager, ProbeUnit};
use marker::{CommonSegment, FingerprintEngine};
use std::sync::Arc;
use support::ProbeScenario;

struct KindEngine {
    intro_secs: f32,
    outro_secs: f32,
}
impl Default for KindEngine {
    fn default() -> Self {
        Self {
            intro_secs: 60.0,
            outro_secs: 3.0,
        }
    }
}
impl FingerprintEngine for KindEngine {
    fn extract_at(
        &self,
        _: &std::path::Path,
        _: u32,
        _: u32,
        _: &marker::WorkControl,
    ) -> Result<Vec<u32>, String> {
        unreachable!("capture engine supplies all samples")
    }
    fn compare_fingerprints(
        &self,
        a: &[u32],
        b: &[u32],
        min: f32,
        max: f32,
    ) -> marker::PairFingerprintDecision {
        match self.find_common_segment(a, b, min, max) {
            Some(candidate) => marker::PairFingerprintDecision::Candidates(vec![candidate]),
            None => marker::PairFingerprintDecision::NoMatch,
        }
    }
    fn find_common_segment(
        &self,
        first: &[u32],
        _: &[u32],
        _: f32,
        _: f32,
    ) -> Option<CommonSegment> {
        let duration = if first[0] < 100 {
            self.intro_secs
        } else {
            self.outro_secs
        };
        if duration == 0.0 {
            return None;
        }
        Some(CommonSegment {
            start1_sec: 30.0,
            end1_sec: 30.0 + duration,
            start2_sec: 30.0,
            end2_sec: 30.0 + duration,
            duration_sec: duration,
            score: 0.0,
        })
    }
}
impl marker::FingerprintCaptureEngine for KindEngine {
    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        Ok(support::fixture_capture_window(
            request.window.clone(),
            vec![if request.window.start_ms == 0 { 1 } else { 101 }, 2],
        ))
    }
}
async fn scenario(mode: &str) -> ProbeScenario {
    let mut s = ProbeScenario::cached_season();
    s.manager.shutdown_workers().await.unwrap();
    let mut config = s.store.get_scrape_config().unwrap().setting;
    config.fingerprint_sampling_mode = Some(mode.into());
    s.store.save_scrape_config(&config).unwrap();
    for row in &s.ledgers {
        let id = row.file.file_id.to_string();
        let mut cache = s.store.get_fingerprint_cache(&id).unwrap().unwrap();
        cache.intro.words = vec![1, 2];
        cache.outro.as_mut().unwrap().words = vec![101, 2];
        s.store.put_fingerprint_cache(&id, &cache).unwrap();
    }
    s.manager = Arc::new(
        ProbeManager::with_engines(
            s.store.clone(),
            Arc::new(KindEngine::default()),
            Arc::new(KindEngine::default()),
        )
        .unwrap(),
    );
    s.manager.set_clock(s.clock.clone());
    assert!(s.manager.try_start_workers());
    s
}
fn restart(s: &mut ProbeScenario, engine: Arc<KindEngine>) {
    s.manager =
        Arc::new(ProbeManager::with_engines(s.store.clone(), engine.clone(), engine).unwrap());
    s.manager.set_clock(s.clock.clone());
    assert!(s.manager.try_start_workers());
}
fn unit(row: &domain::FileCoverage) -> ProbeUnit {
    ProbeUnit {
        row: row.clone(),
        kind: domain::MediaKind::Tv,
        force_fingerprint: true,
        reuse_fingerprint_cache: true,
        overwrite_markers: true,
        reuse_media_info_cache: true,
        marker_refresh_id: None,
        job_id: None,
    }
}
async fn run(s: &ProbeScenario, refresh: bool) -> store::ProbeJob {
    if refresh {
        assert_eq!(
            s.manager
                .enqueue_marker_refresh(s.ledgers.iter().map(unit).collect()),
            s.ledgers.len()
        );
    } else {
        assert!(s.manager.enqueue(unit(&s.ledgers[0])));
    }
    wait(s, refresh).await
}
async fn wait(s: &ProbeScenario, refresh: bool) -> store::ProbeJob {
    let job = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let job = if refresh {
                s.store
                    .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
                    .unwrap()
            } else {
                s.store
                    .latest_probe_job_for_scope(&format!("ledger:{}", s.ledgers[0].file.file_id))
                    .unwrap()
            };
            if let Some(job) = job
                && !job.is_active()
            {
                break job;
            }
            if !s
                .store
                .pending_probe_analysis_keys(None, 1)
                .unwrap()
                .is_empty()
            {
                s.clock.set(s.clock.now_ms() + 2_000);
                s.manager.wake_dispatch();
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    s.manager.shutdown_workers().await.unwrap();
    job
}
fn outcome(s: &ProbeScenario, job: &store::ProbeJob) -> serde_json::Value {
    let units = s.store.probe_job_units(&job.id).unwrap();
    serde_json::from_str(
        units
            .iter()
            .find(|u| u.ledger_id == s.ledgers[0].file.file_id.to_string())
            .unwrap()
            .detection_outcome_json
            .as_deref()
            .unwrap(),
    )
    .unwrap()
}
async fn partial(mode: &str, refresh: bool) {
    let mut s = scenario(mode).await;
    if mode == "adaptive" && !refresh {
        s.manager.shutdown_workers().await.unwrap();
        restart(
            &mut s,
            Arc::new(KindEngine {
                intro_secs: 60.0,
                outro_secs: 60.0,
            }),
        );
        assert_eq!(
            s.manager
                .enqueue_marker_refresh(s.ledgers[1..].iter().map(unit).collect()),
            7
        );
        assert_eq!(wait(&s, true).await.status, "succeeded");
        assert!(
            s.store
                .get_file_marker(s.ledgers[0].file.file_id, s.ledgers[0].units[0])
                .unwrap()
                .is_none()
        );
        restart(&mut s, Arc::new(KindEngine::default()));
    }
    let job = run(&s, refresh).await;
    let row = &s.ledgers[0];
    let marker = s
        .store
        .get_file_marker(row.file.file_id, row.units[0])
        .unwrap()
        .expect("independently verified Intro must publish");
    assert_eq!(
        (marker.intro_start_ms, marker.intro_end_ms),
        (Some(30_000), Some(90_000))
    );
    assert_eq!(marker.outro_start_ms, None);
    assert_eq!(job.status, "succeeded");
    let outcome = outcome(&s, &job);
    assert_eq!(outcome["status"], "partial");
    assert_eq!(outcome["kinds"]["intro"]["status"], "verified");
    assert_eq!(outcome["kinds"]["outro"]["status"], "uncertain");
    assert!(
        outcome["kinds"]["outro"]["reason"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
    );
    let frames = s
        .store
        .current_chapter_frame_task(row.file.file_id)
        .unwrap()
        .expect("Intro publication must atomically create frame obligation");
    assert_eq!(frames.status.state, store::ChapterFrameState::Queued);
    let reopened = store::Store::open(s.tmp.path()).unwrap();
    assert_eq!(
        reopened
            .current_chapter_frame_task(row.file.file_id)
            .unwrap()
            .unwrap()
            .task,
        frames.task
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_fullwindow_publishes_verified_intro_independently() {
    partial("full_window", false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_fullwindow_publishes_verified_intro_independently() {
    partial("full_window", true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_adaptive_publishes_verified_intro_independently() {
    partial("adaptive", false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_adaptive_publishes_verified_intro_independently() {
    partial("adaptive", true).await;
}

mod guards {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Invalidate {
        s: Arc<store::Store>,
        target: domain::FileCoverage,
        reference: domain::FileCoverage,
        cancel: bool,
        refresh: bool,
        changed: AtomicBool,
        released: parking_lot::Mutex<bool>,
        resume: parking_lot::Condvar,
    }
    impl FingerprintEngine for Invalidate {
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
            a: &[u32],
            b: &[u32],
            min: f32,
            max: f32,
        ) -> Option<CommonSegment> {
            if !self.changed.swap(true, Ordering::SeqCst) {
                if self.cancel {
                    let job = if self.refresh {
                        self.s
                            .latest_marker_refresh_for_season(
                                &self.target.file.media_id.to_string(),
                                1,
                            )
                            .unwrap()
                    } else {
                        self.s
                            .latest_probe_job_for_scope(&format!(
                                "ledger:{}",
                                self.target.file.file_id
                            ))
                            .unwrap()
                    }
                    .unwrap();
                    self.s
                        .cancel_probe_job(&job.id, "cancel during kind analysis")
                        .unwrap();
                } else {
                    std::fs::write(
                        &self.reference.file.path,
                        "http://127.0.0.1:8080/new-reference.mkv\n",
                    )
                    .unwrap();
                }
                let mut released = self.released.lock();
                self.resume.wait_while_for(
                    &mut released,
                    |done| !*done,
                    std::time::Duration::from_secs(10),
                );
                assert!(*released, "marker guard resume timed out");
            }
            KindEngine::default().find_common_segment(a, b, min, max)
        }
    }
    async fn rejected(cancel: bool, refresh: bool) {
        let mut s = scenario("full_window").await;
        s.manager.shutdown_workers().await.unwrap();
        let engine = Arc::new(Invalidate {
            s: s.store.clone(),
            target: s.ledgers[0].clone(),
            reference: s.ledgers[1].clone(),
            cancel,
            refresh,
            changed: AtomicBool::new(false),
            released: parking_lot::Mutex::new(false),
            resume: parking_lot::Condvar::new(),
        });
        s.manager = Arc::new(
            ProbeManager::with_engines(
                s.store.clone(),
                engine.clone(),
                Arc::new(KindEngine::default()),
            )
            .unwrap(),
        );
        s.manager.set_clock(s.clock.clone());
        assert!(s.manager.try_start_workers());
        if refresh {
            assert_eq!(
                s.manager
                    .enqueue_marker_refresh(s.ledgers.iter().map(unit).collect()),
                8
            );
        } else {
            assert!(s.manager.enqueue(unit(&s.ledgers[0])));
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !engine.changed.load(Ordering::SeqCst) {
                s.clock.set(s.clock.now_ms() + 2_000);
                s.manager.wake_dispatch();
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // Poll shutdown before releasing comparison, so a later valid generation
        // cannot race this assertion about the single stale prepared transaction.
        let shutdown = s.manager.shutdown_workers();
        tokio::pin!(shutdown);
        std::future::poll_fn(|cx| {
            use std::future::Future;
            assert!(shutdown.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        *engine.released.lock() = true;
        engine.resume.notify_all();
        shutdown.await.unwrap();
        for row in &s.ledgers {
            assert!(
                s.store
                    .get_file_marker(row.file.file_id, row.units[0])
                    .unwrap()
                    .is_none(),
                "rejected prepared partial must not publish any target"
            );
            assert!(
                s.store
                    .current_chapter_frame_task(row.file.file_id)
                    .unwrap()
                    .is_none()
            );
        }
        let job = if refresh {
            s.store
                .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
                .unwrap()
        } else {
            s.store
                .latest_probe_job_for_scope(&format!("ledger:{}", s.ledgers[0].file.file_id))
                .unwrap()
        }
        .unwrap();
        assert_ne!(job.status, "succeeded");
        assert!(
            s.store
                .probe_job_units(&job.id)
                .unwrap()
                .iter()
                .all(|unit| unit.detection_outcome_json.is_none())
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_ordinary_partial_cannot_publish() {
        rejected(true, false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_refresh_partial_cannot_publish() {
        rejected(true, true).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changed_reference_rejects_ordinary_partial() {
        rejected(false, false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changed_reference_rejects_atomic_refresh_partial() {
        rejected(false, true).await;
    }
}
mod merge {
    use super::*;
    pub(super) fn old_marker(s: &ProbeScenario, locked: bool) -> store::StoredFileMarker {
        let row = &s.ledgers[0];
        let marker = store::StoredFileMarker {
            file_id: row.file.file_id,
            version: row.file.version.clone(),
            unit: row.units[0],
            intro_start_ms: Some(10_000),
            intro_end_ms: Some(70_000),
            outro_start_ms: Some(2_300_000),
            outro_end_ms: Some(2_350_000),
            source: if locked { "manual" } else { "fingerprint" }.into(),
            locked,
            updated_at: 1,
        };
        s.store.put_fixture_marker(&marker).unwrap();
        s.store
            .get_file_marker(marker.file_id, marker.unit)
            .unwrap()
            .unwrap()
    }
    pub(super) fn marker(s: &ProbeScenario) -> store::StoredFileMarker {
        let row = &s.ledgers[0];
        s.store
            .get_file_marker(row.file.file_id, row.units[0])
            .unwrap()
            .unwrap()
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn uncertain_outro_retains_only_accepted_current_version_value() {
        let s = scenario("full_window").await;
        let old = old_marker(&s, false);
        let job = run(&s, false).await;
        let after = marker(&s);
        assert_eq!(after.intro_start_ms, Some(30_000));
        assert_eq!(
            (after.outro_start_ms, after.outro_end_ms),
            (old.outro_start_ms, old.outro_end_ms)
        );
        let outcome = outcome(&s, &job);
        assert_eq!(outcome["status"], "partial");
        assert_eq!(outcome["kinds"]["outro"]["retained_previous"], true);
        assert_eq!(outcome["kinds"]["intro"]["retained_previous"], false);
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partial_new_revision_does_not_copy_previous_version_outro() {
        let mut s = scenario("full_window").await;
        old_marker(&s, false);
        let old = s.ledgers[0].clone();
        let id = old.file.file_id.to_string();
        let mut cache = s.store.get_fingerprint_cache(&id).unwrap().unwrap();
        let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        let mut file = old.file.clone();
        std::fs::write(&file.path, "http://127.0.0.1:8080/replaced.mkv\n").unwrap();
        file.version.source_version = api::fingerprint_job::current_source_version(&file.path);
        s.store
            .publish_files(
                &store::library_write::WriteScope {
                    library_id: file.library_id,
                    config_revision: s
                        .store
                        .library_config_revision(&file.library_id.to_string())
                        .unwrap(),
                },
                &[store::library_write::FilePublication {
                    file: &file,
                    units: &old.units,
                    expected_version: Some(&old.file.version),
                    nfo_observation: None,
                    probe_required: false,
                }],
                2000,
            )
            .unwrap();
        s.ledgers[0] = s.store.file_coverage_by_id(file.file_id).unwrap().unwrap();
        assert_ne!(s.ledgers[0].file.version, old.file.version);
        cache.cache_key = api::fingerprint_job::fingerprint_cache_key_with_profile(
            &s.ledgers[0].file.version.source_version,
            180,
            Some(2_400_000),
            &api::fingerprint_job::profile_for_source(Some(&support::fixture_source())),
        );
        s.store.put_fingerprint_cache(&id, &cache).unwrap();
        s.store
            .put_file_meta_versioned(
                &id,
                &tracks,
                Some(&s.ledgers[0].file.version.source_version),
                Some(2_400_000),
            )
            .unwrap();
        run(&s, false).await;
        let after = marker(&s);
        assert_eq!(after.version, s.ledgers[0].file.version);
        assert_eq!(after.intro_start_ms, Some(30_000));
        assert_eq!(after.outro_start_ms, None);
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn all_uncertain_preserves_marker_chapters_and_frame_generation() {
        let mut s = scenario("full_window").await;
        run(&s, false).await;
        let before = marker(&s);
        let row = &s.ledgers[0];
        let chapters = s
            .store
            .get_cached_chapters(&row.file.file_id.to_string())
            .unwrap();
        let frames = s
            .store
            .current_chapter_frame_task(row.file.file_id)
            .unwrap();
        restart(
            &mut s,
            Arc::new(KindEngine {
                intro_secs: 3.0,
                outro_secs: 3.0,
            }),
        );
        let job = run(&s, true).await;
        assert_eq!(job.status, "succeeded");
        assert_eq!(marker(&s), before);
        let row = &s.ledgers[0];
        assert_eq!(
            s.store
                .get_cached_chapters(&row.file.file_id.to_string())
                .unwrap(),
            chapters
        );
        assert_eq!(
            s.store
                .current_chapter_frame_task(row.file.file_id)
                .unwrap(),
            frames
        );
        let outcome = outcome(&s, &job);
        assert_eq!(outcome["status"], "uncertain");
        for kind in ["intro", "outro"] {
            assert_eq!(outcome["kinds"][kind]["status"], "uncertain");
            assert!(
                outcome["kinds"][kind]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("verification_unresolved")
            );
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn locked_manual_marker_is_unchanged_by_partial_refresh() {
        let s = scenario("full_window").await;
        let old = old_marker(&s, true);
        let job = run(&s, true).await;
        assert_eq!(job.status, "succeeded");
        assert_eq!(marker(&s), old);
        let result = outcome(&s, &job);
        assert_eq!(result["kinds"]["intro"]["decision"], "verified");
        assert_eq!(
            result["kinds"]["intro"]["retained_previous"], true,
            "manual lock preserves the actual published kind despite fresh recognition"
        );
    }
    async fn query_season1_markers_http(s: &ProbeScenario) -> serde_json::Value {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let token = "marker-pub-secret";
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = api::ApiState::new_arc(
            s.store.clone(),
            token.into(),
            indexer::RegistrySnapshot::builtin().unwrap(),
            Arc::new(api::HttpFetcher::new()),
            Arc::new(downloader::MemoryDownloader::new(dir.path().join("stage"))),
        )
        .unwrap();
        let app = api::router(state);
        let row = &s.ledgers[0];
        let url = format!(
            "/api/v1/libraries/{}/items/{}/markers?season=1",
            row.file.library_id, row.file.media_id
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(&url)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["ok"], true, "{body}");
        body["data"].clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn strict_no_match_clears_only_covered_outro() {
        for covered in [true, false] {
            let mut s = scenario("full_window").await;
            s.manager.shutdown_workers().await.unwrap();
            let mut old = old_marker(&s, false);
            if !covered {
                old.outro_start_ms = Some(2_100_000);
                old.outro_end_ms = Some(2_150_000);
                s.store.put_fixture_marker(&old).unwrap();
            }
            restart(
                &mut s,
                Arc::new(KindEngine {
                    intro_secs: 60.0,
                    outro_secs: 0.0,
                }),
            );
            let job = run(&s, true).await;
            let after = marker(&s);
            assert_eq!(after.intro_start_ms, Some(30_000));
            assert_eq!(
                after.outro_start_ms,
                if covered { None } else { old.outro_start_ms }
            );
            let outcome = outcome(&s, &job);
            assert_eq!(
                outcome["status"],
                if covered { "verified" } else { "partial" }
            );
            assert_eq!(
                outcome["kinds"]["outro"]["decision"], "no_match",
                "raw NoMatch must remain visible even if absence coverage refuses clearing"
            );
            assert_eq!(
                outcome["kinds"]["outro"]["status"],
                if covered { "no_match" } else { "uncertain" }
            );

            let diag = query_season1_markers_http(&s).await;
            let fid_s = s.ledgers[0].file.file_id.to_string();
            let row = diag["episodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["file_id"] == fid_s)
                .expect("target file_id row must exist in markers response");
            assert_eq!(row["detection"]["intro"]["status"], "verified");
            assert_eq!(row["detection"]["intro"]["reason_label"], "声纹共识已验证");
            assert_eq!(row["detection"]["outro"]["decision"], "no_match");
            if covered {
                assert_eq!(row["detection"]["outro"]["status"], "no_match");
                assert_eq!(row["detection"]["outro"]["reason_label"], "无匹配片段");
                assert!(row["marker"]["outro_start_ms"].is_null());
                assert!(row["marker"]["outro_end_ms"].is_null());
            } else {
                assert_eq!(row["detection"]["outro"]["status"], "uncertain");
                assert!(
                    row["detection"]["outro"]["reason"]
                        .as_str()
                        .unwrap_or("")
                        .contains("previous_interval_outside_complete_capture"),
                    "unexpected outro reason: {row}"
                );
                assert_eq!(
                    row["detection"]["outro"]["reason_label"],
                    "采样未完整覆盖原标记，保留原标记"
                );
                assert_eq!(row["marker"]["outro_start_ms"].as_i64(), old.outro_start_ms);
                assert_eq!(row["marker"]["outro_end_ms"].as_i64(), old.outro_end_ms);
            }

            // Control: another episode in the same season with no previous outro marker is definite no_match.
            let fid1_s = s.ledgers[1].file.file_id.to_string();
            if let Some(ep1) = diag["episodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["file_id"] == fid1_s)
                && !ep1["detection"]["outro"].is_null()
            {
                assert_eq!(ep1["detection"]["outro"]["status"], "no_match");
                assert_eq!(ep1["detection"]["outro"]["reason_label"], "无匹配片段");
            }
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn later_verified_outro_keeps_uncertain_current_intro() {
        let mut s = scenario("full_window").await;
        run(&s, false).await;
        restart(
            &mut s,
            Arc::new(KindEngine {
                intro_secs: 3.0,
                outro_secs: 60.0,
            }),
        );
        let job = run(&s, true).await;
        let after = marker(&s);
        assert_eq!(
            (after.intro_start_ms, after.intro_end_ms),
            (Some(30_000), Some(90_000))
        );
        assert_eq!(
            (after.outro_start_ms, after.outro_end_ms),
            (Some(2_250_000), Some(2_310_000))
        );
        assert_eq!(outcome(&s, &job)["status"], "partial");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn uncertain_start_only_outro_survives_independent_intro_absence() {
        let mut s = scenario("full_window").await;
        s.manager.shutdown_workers().await.unwrap();
        let mut old = old_marker(&s, false);
        old.outro_end_ms = None;
        s.store.put_fixture_marker(&old).unwrap();
        restart(
            &mut s,
            Arc::new(KindEngine {
                intro_secs: 0.0,
                outro_secs: 3.0,
            }),
        );
        let job = run(&s, true).await;
        let after = marker(&s);
        assert_eq!((after.intro_start_ms, after.intro_end_ms), (None, None));
        assert_eq!(
            (after.outro_start_ms, after.outro_end_ms),
            (old.outro_start_ms, None)
        );
        let outcome = outcome(&s, &job);
        assert_eq!(outcome["status"], "partial");
        assert_eq!(outcome["kinds"]["outro"]["retained_previous"], true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn locked_empty_intro_is_reported_protected_from_fresh_recognition() {
        let s = scenario("full_window").await;
        let mut old = old_marker(&s, true);
        old.intro_start_ms = None;
        old.intro_end_ms = None;
        s.store.put_fixture_marker(&old).unwrap();
        let job = run(&s, true).await;
        let after = marker(&s);
        assert_eq!((after.intro_start_ms, after.intro_end_ms), (None, None));
        let result = outcome(&s, &job);
        assert_eq!(result["kinds"]["intro"]["decision"], "verified");
        assert_eq!(
            result["kinds"]["intro"]["retained_previous"], true,
            "protection retains the old absence too; the new Intro was not adopted"
        );
    }
}
mod models {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changed_intro_model_revisits_partial_files_with_same_reference_evidence() {
        let mut s = scenario("adaptive").await;
        let first = run(&s, true).await;
        assert_eq!(outcome(&s, &first)["status"], "partial");
        let other = &s.ledgers[1];
        let before = s
            .store
            .latest_probe_job_for_ledger(&other.file.file_id.to_string())
            .unwrap()
            .unwrap();
        let before_marker = s
            .store
            .get_file_marker(other.file.file_id, other.units[0])
            .unwrap()
            .unwrap();
        assert_eq!(before_marker.intro_end_ms, Some(90_000));
        restart(
            &mut s,
            Arc::new(KindEngine {
                intro_secs: 80.0,
                outro_secs: 3.0,
            }),
        );
        assert!(s.manager.enqueue(unit(&s.ledgers[0])));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !s.store.recover_probe_jobs().unwrap().is_empty() {
                s.clock.set(s.clock.now_ms() + 2_000);
                s.manager.wake_dispatch();
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        s.manager.shutdown_workers().await.unwrap();
        let other = &s.ledgers[1];
        let after = s
            .store
            .latest_probe_job_for_ledger(&other.file.file_id.to_string())
            .unwrap()
            .unwrap();
        assert_ne!(
            after, before,
            "a changed accepted-kind model must create a successor for a partial file"
        );
        let units = s.store.probe_job_units(&after).unwrap();
        let result: serde_json::Value =
            serde_json::from_str(units[0].detection_outcome_json.as_deref().unwrap()).unwrap();
        assert_eq!(result["status"], "partial");
        assert_eq!(result["kinds"]["intro"]["status"], "verified");
        let previous: serde_json::Value = serde_json::from_str(
            s.store
                .probe_job_units(&before)
                .unwrap()
                .iter()
                .find(|u| u.ledger_id == other.file.file_id.to_string())
                .unwrap()
                .detection_outcome_json
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            result["available_reference_key"], previous["available_reference_key"],
            "followup must be caused by changed models, not changed capture evidence"
        );
        assert_ne!(
            result["model_reference_key"],
            previous["model_reference_key"]
        );
        let marker = s
            .store
            .get_file_marker(other.file.file_id, other.units[0])
            .unwrap()
            .unwrap();
        assert_eq!(marker.intro_end_ms, Some(110_000));
        assert_eq!(marker.outro_start_ms, before_marker.outro_start_ms);
    }
}

mod adaptive_absence {
    use super::*;
    use marker::{FingerprintCaptureEngine, PairFingerprintDecision, SampleWindow};
    use std::sync::Mutex;

    struct TailEngine {
        missing_target: bool,
        truncated: bool,
        requests: Mutex<Vec<SampleWindow>>,
    }
    impl FingerprintEngine for TailEngine {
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
            a: &[u32],
            b: &[u32],
            _: f32,
            _: f32,
        ) -> Option<CommonSegment> {
            let tail = a[0] >= 600_000;
            if tail && self.missing_target && (a[2] == 1 || b[2] == 1) {
                return None;
            }
            let start = if tail { 2_250_000 } else { 30_000 };
            let end = start + 60_000;
            if a[0] > start || b[0] > start || a[1] < end || b[1] < end {
                return None;
            }
            Some(CommonSegment {
                start1_sec: (start - a[0]) as f32 / 1000.,
                end1_sec: (end - a[0]) as f32 / 1000.,
                start2_sec: (start - b[0]) as f32 / 1000.,
                end2_sec: (end - b[0]) as f32 / 1000.,
                duration_sec: 60.,
                score: 0.,
            })
        }
        fn compare_fingerprints(
            &self,
            a: &[u32],
            b: &[u32],
            min: f32,
            max: f32,
        ) -> PairFingerprintDecision {
            match self.find_common_segment(a, b, min, max) {
                Some(candidate) => PairFingerprintDecision::Candidates(vec![candidate]),
                None => PairFingerprintDecision::NoMatch,
            }
        }
    }
    impl FingerprintCaptureEngine for TailEngine {
        fn capture_window(
            &self,
            r: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            self.requests.lock().unwrap().push(r.window.clone());
            let episode = r
                .path
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .rsplit('E')
                .next()
                .unwrap()
                .parse::<u32>()
                .unwrap();
            let mut captured = support::fixture_capture_window(
                r.window.clone(),
                vec![
                    r.window.start_ms as u32,
                    r.window.end_ms as u32,
                    episode,
                    19,
                ],
            );
            if self.truncated && r.window.start_ms >= 600_000 {
                captured.pcm_duration_ms = Some(r.window.duration_ms() - 5_000);
            }
            Ok(captured)
        }
    }
    fn engine(missing_target: bool, truncated: bool) -> Arc<TailEngine> {
        Arc::new(TailEngine {
            missing_target,
            truncated,
            requests: Mutex::new(vec![]),
        })
    }
    fn start(s: &mut ProbeScenario, engine: Arc<TailEngine>) {
        s.manager =
            Arc::new(ProbeManager::with_engines(s.store.clone(), engine.clone(), engine).unwrap());
        s.manager.set_clock(s.clock.clone());
        assert!(s.manager.try_start_workers());
    }
    async fn seeded() -> ProbeScenario {
        let mut s = scenario("adaptive").await;
        s.manager.shutdown_workers().await.unwrap();
        // Clear the template scenario's dummy KindEngine cache on the target episode so
        // adaptive ordinary probes under ReuseValid actually capture with TailEngine.
        s.store
            .delete_fingerprint_cache(&s.ledgers[0].file.file_id.to_string())
            .unwrap();
        start(&mut s, engine(false, false));
        assert_eq!(
            s.manager.enqueue_marker_refresh_with_policy(
                s.ledgers[1..].iter().map(unit).collect(),
                api::fingerprint_job::CapturePolicy::Recapture,
            ),
            7
        );
        assert_eq!(wait(&s, true).await.status, "succeeded");
        s
    }
    fn full_plan(s: &ProbeScenario, refresh: bool) -> String {
        let id = s.ledgers[0].file.file_id.to_string();
        let job = "recovered-full-tail";
        assert!(
            s.store
                .create_probe_job(
                    job,
                    if refresh {
                        "marker_refresh"
                    } else {
                        "fingerprint_probe"
                    },
                    &s.media_id.to_string(),
                    Some(1),
                    &if refresh {
                        format!("marker_refresh:{}:1", s.media_id)
                    } else {
                        format!("ledger:{id}")
                    },
                    &[store::ProbeJobUnitSpec {
                        ledger_id: &id,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true
                    }],
                )
                .unwrap()
        );
        let plan = serde_json::json!({"searches":[
            {"kind":"intro","windows":[],"pending":{"start_ms":0,"end_ms":180_000},"terminal_reason":null},
            {"kind":"outro","windows":[],"pending":{"start_ms":2_220_000,"end_ms":2_400_000},"terminal_reason":null}
        ],"selected_samples":[],"policy":marker::SamplingPolicy { max_windows_per_kind:3, ..Default::default() },"sampling_mode":"adaptive"});
        assert!(
            s.store
                .put_probe_sampling_plan(job, &id, &plan.to_string())
                .unwrap()
        );
        job.into()
    }
    async fn absence(refresh: bool, narrow: bool, truncated: bool, covered: bool) {
        let mut s = seeded().await;
        let mut old = merge::old_marker(&s, false);
        if !covered {
            old.outro_start_ms = Some(2_100_000);
            old.outro_end_ms = Some(2_150_000);
            s.store.put_fixture_marker(&old).unwrap();
        }
        let engine = engine(true, truncated);
        if !narrow {
            full_plan(&s, refresh);
        }
        start(&mut s, engine.clone());
        if narrow {
            let mut request = unit(&s.ledgers[0]);
            request.reuse_fingerprint_cache = false;
            if refresh {
                assert_eq!(s.manager.enqueue_marker_refresh(vec![request]), 1);
            } else {
                assert!(s.manager.enqueue(request));
            }
        }
        let job = wait(&s, refresh).await;
        assert_eq!(job.status, "succeeded");
        let after = merge::marker(&s);
        assert_eq!(
            (after.intro_start_ms, after.intro_end_ms),
            (Some(30_000), Some(90_000))
        );
        let clears = covered && !truncated;
        assert_eq!(
            (after.outro_start_ms, after.outro_end_ms),
            if clears {
                (None, None)
            } else {
                (old.outro_start_ms, old.outro_end_ms)
            }
        );
        let result = outcome(&s, &job);
        assert_eq!(
            result["kinds"]["outro"]["status"],
            if clears { "no_match" } else { "uncertain" }
        );
        assert_eq!(result["kinds"]["outro"]["retained_previous"], !clears);
        assert_eq!(result["kinds"]["intro"]["retained_previous"], false);
        if !truncated {
            assert_eq!(result["kinds"]["outro"]["decision"], "no_match");
        }
        let tails = engine
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.start_ms >= 600_000)
            .map(|w| (w.start_ms, w.end_ms))
            .collect::<Vec<_>>();
        assert_eq!(
            tails,
            if narrow && truncated {
                vec![(2_240_000, 2_320_000)]
            } else if narrow {
                vec![(2_240_000, 2_320_000), (2_220_000, 2_400_000)]
            } else {
                vec![(2_220_000, 2_400_000)]
            }
        );
        let units = s.store.probe_job_units(&job.id).unwrap();
        let plan: serde_json::Value =
            serde_json::from_str(units[0].sampling_plan_json.as_deref().unwrap()).unwrap();
        let selected = plan["selected_samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| {
                s.store
                    .fingerprint_sample_by_id(id.as_str().unwrap())
                    .unwrap()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(selected.iter().any(|sample| sample.kind == "outro"
            && sample.window_start_ms
                == if narrow && truncated {
                    2_240_000
                } else {
                    2_220_000
                }
            && sample.window_end_ms
                == if narrow && truncated {
                    2_320_000
                } else {
                    2_400_000
                }
            && sample.captured_job_id == job.id));
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_adaptive_initial_full_tail_preserves_strict_absence() {
        absence(false, false, false, true).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_adaptive_initial_full_tail_preserves_strict_absence() {
        absence(true, false, false, true).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_adaptive_narrow_then_full_tail_preserves_strict_absence() {
        absence(false, true, false, true).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_adaptive_narrow_then_full_tail_preserves_strict_absence() {
        absence(true, true, false, true).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adaptive_full_tail_absence_retains_truncated_and_outside_markers() {
        for refresh in [false, true] {
            for narrow in [false, true] {
                absence(refresh, narrow, true, true).await;
                absence(refresh, narrow, false, false).await;
            }
        }
    }
}
