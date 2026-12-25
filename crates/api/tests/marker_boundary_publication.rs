#[path = "probe_retry_support.rs"]
mod support;
use api::probe_manager::clock::ProbeClock;
use api::probe_manager::{ProbeManager, ProbeUnit};
use marker::{CommonSegment, FingerprintEngine};
use std::sync::Arc;
use support::ProbeScenario;

struct FixedCandidate;
impl FingerprintEngine for FixedCandidate {
    fn extract_at(
        &self,
        _: &std::path::Path,
        _: u32,
        _: u32,
        _: &marker::WorkControl,
    ) -> Result<Vec<u32>, String> {
        unreachable!("all samples are injected or cached")
    }
    fn find_common_segment(&self, _: &[u32], _: &[u32], _: f32, _: f32) -> Option<CommonSegment> {
        Some(CommonSegment {
            start1_sec: 30.0,
            end1_sec: 90.0,
            start2_sec: 30.0,
            end2_sec: 90.0,
            duration_sec: 60.0,
            score: 0.0,
        })
    }
}
impl marker::FingerprintCaptureEngine for FixedCandidate {
    fn capture_window(
        &self,
        request: &marker::CaptureRequest,
    ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
        Ok(support::fixture_capture_window(
            request.window.clone(),
            vec![1, 2, 3, 4],
        ))
    }
}
async fn scenario() -> ProbeScenario {
    let mut scenario = ProbeScenario::cached_season();
    scenario.manager.shutdown_workers().await.unwrap();
    scenario.manager = Arc::new(
        ProbeManager::with_engines(
            scenario.store.clone(),
            Arc::new(FixedCandidate),
            Arc::new(FixedCandidate),
        )
        .unwrap(),
    );
    scenario.manager.set_clock(scenario.clock.clone());
    assert!(scenario.manager.try_start_workers());
    scenario
}
fn unit(row: &domain::FileCoverage, overwrite: bool) -> ProbeUnit {
    ProbeUnit {
        row: row.clone(),
        kind: domain::MediaKind::Tv,
        force_fingerprint: true,
        reuse_fingerprint_cache: true,
        overwrite_markers: overwrite,
        reuse_media_info_cache: true,
        marker_refresh_id: None,
        job_id: None,
    }
}
async fn probe(scenario: &ProbeScenario) {
    let row = &scenario.ledgers[0];
    assert!(scenario.manager.enqueue(unit(row, false)));
    finish_probe(scenario).await;
}
fn advance_analysis(scenario: &ProbeScenario) {
    if !scenario
        .store
        .pending_probe_analysis_keys(None, 1)
        .unwrap()
        .is_empty()
    {
        scenario.clock.set(scenario.clock.now_ms() + 2_000);
        scenario.manager.wake_dispatch();
    }
}
async fn finish_probe(scenario: &ProbeScenario) {
    let row = &scenario.ledgers[0];
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if scenario
                .store
                .latest_probe_job_for_scope(&format!("ledger:{}", row.file.file_id))
                .unwrap()
                .is_some_and(|job| !job.is_active())
                && !scenario.manager.is_queued(&row.file.file_id.to_string())
            {
                break;
            }
            advance_analysis(scenario);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    scenario.manager.shutdown_workers().await.unwrap();
}
fn latest_outcome(scenario: &ProbeScenario) -> serde_json::Value {
    let id = scenario.ledgers[0].file.file_id.to_string();
    let job = scenario
        .store
        .latest_probe_job_for_ledger(&id)
        .unwrap()
        .unwrap();
    let units = scenario.store.probe_job_units(&job).unwrap();
    serde_json::from_str(
        units
            .iter()
            .find(|unit| unit.ledger_id == id)
            .unwrap()
            .detection_outcome_json
            .as_deref()
            .unwrap(),
    )
    .unwrap()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fullwindow_publication_uses_captured_origin_and_actual_pcm_coverage() {
    struct ObservedWindow;
    impl marker::FingerprintCaptureEngine for ObservedWindow {
        fn capture_window(
            &self,
            request: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            // The capture seam reports its observed window. Publication must not
            // replace this origin with the requested fractional-duration offset.
            assert_eq!(
                request.window,
                marker::SampleWindow::new(1_620_750, 1_800_750)
            );
            let mut captured =
                support::fixture_capture_window(request.window.clone(), vec![4, 5, 6]);
            // Captured PCM origin leads by +40ms (within MAX_START_PACKET_SKEW_MS).
            // Publication must use this captured origin rather than request.window.start_ms.
            captured.metrics.contiguous_pcm_start_ms = Some(1_620_790);
            captured.pcm_duration_ms = Some(request.window.duration_ms() - 40);
            Ok(captured)
        }
    }
    let mut scenario = scenario().await;
    scenario.manager.shutdown_workers().await.unwrap();
    for (idx, row) in scenario.ledgers.iter().enumerate() {
        let key = row.file.file_id.to_string();
        let mut cache = scenario.store.get_fingerprint_cache(&key).unwrap().unwrap();
        cache.media_duration_ms = Some(1_800_750);
        let outro = cache.outro.as_mut().unwrap();
        let window = if idx == 0 {
            marker::SampleWindow::new(1_620_000, 1_800_000)
        } else {
            marker::SampleWindow::new(1_620_750, 1_800_750)
        };
        *outro = support::fixture_capture_window(window, outro.words.clone());
        scenario.store.put_fingerprint_cache(&key, &cache).unwrap();
        let tracks = scenario.store.get_file_meta(&key).unwrap().unwrap();
        scenario
            .store
            .put_file_meta_versioned(
                &key,
                &tracks,
                Some(&row.file.version.source_version),
                cache.media_duration_ms,
            )
            .unwrap();
    }
    scenario.manager = Arc::new(
        ProbeManager::with_engines(
            scenario.store.clone(),
            Arc::new(FixedCandidate),
            Arc::new(ObservedWindow),
        )
        .unwrap(),
    );
    assert!(scenario.manager.try_start_workers());
    probe(&scenario).await;
    let result = scenario
        .store
        .get_fixture_marker(scenario.media_id, Some(1), Some(1))
        .unwrap()
        .unwrap();
    assert_eq!(
        (result.intro_start_ms, result.intro_end_ms),
        (Some(30_000), Some(90_000))
    );
    assert_eq!(
        (result.outro_start_ms, result.outro_end_ms),
        (Some(1_650_790), Some(1_710_790))
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_word_arrays_do_not_publish_incomplete_pcm() {
    let scenario = scenario().await;
    for row in &scenario.ledgers {
        let key = row.file.file_id.to_string();
        let mut cache = scenario.store.get_fingerprint_cache(&key).unwrap().unwrap();
        cache.intro.words = (1..10_000).collect();
        cache.intro.pcm_duration_ms = Some(90_000);
        scenario.store.put_fingerprint_cache(&key, &cache).unwrap();
    }
    probe(&scenario).await;
    let result = scenario
        .store
        .get_fixture_marker(scenario.media_id, Some(1), Some(1))
        .unwrap()
        .unwrap();
    assert_eq!(
        result.intro_start_ms, None,
        "incomplete Intro PCM cannot publish Intro"
    );
    assert_eq!(result.outro_start_ms, Some(2_250_000));
    let outcome = latest_outcome(&scenario);
    assert_eq!(outcome["status"], "partial");
    assert_eq!(outcome["kinds"]["intro"]["status"], "uncertain");
    assert_eq!(outcome["kinds"]["outro"]["status"], "verified");
}
async fn assert_uncertain_refresh_preserves_previous(mode: &str) {
    use api::ScrapeStoreExt;
    let scenario = scenario().await;
    let mut config = scenario.store.get_scrape_config().unwrap().setting;
    config.fingerprint_sampling_mode = Some(mode.into());
    scenario.store.save_scrape_config(&config).unwrap();
    let old = store::StoredFileMarker {
        intro_start_ms: Some(11_000),
        intro_end_ms: Some(80_000),
        outro_start_ms: None,
        outro_end_ms: None,
        source: "fingerprint".into(),
        locked: false,
        updated_at: 1,
        ..store::test_support::fixture_marker(
            &scenario.store,
            scenario.media_id,
            domain::UnitKey::new(1, 1),
        )
    };
    scenario.store.put_fixture_marker(&old).unwrap();
    for row in &scenario.ledgers {
        scenario
            .store
            .put_cached_chapters(
                &row.file.file_id.to_string(),
                &[marker::ChapterMarker {
                    start_ms: 20_000,
                    end_ms: 95_000,
                    title: Some("Source opening".into()),
                    marker_type: Some(marker::MarkerType::IntroStart),
                    synthetic: false,
                }],
            )
            .unwrap();
    }
    assert_eq!(
        scenario
            .manager
            .enqueue_marker_refresh(scenario.ledgers.iter().map(|row| unit(row, true)).collect()),
        scenario.ledgers.len()
    );
    let job = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(job) = scenario
                .store
                .latest_marker_refresh_for_season(&scenario.media_id.to_string(), 1)
                .unwrap()
                && !job.is_active()
            {
                break job;
            }
            advance_analysis(&scenario);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    scenario.manager.shutdown_workers().await.unwrap();
    assert_eq!(job.status, "succeeded");
    let outcome = latest_outcome(&scenario);
    assert_eq!(outcome["status"], "uncertain");
    assert!(
        outcome["reason"]
            .as_str()
            .unwrap()
            .contains("verification_unresolved")
    );
    let after = scenario
        .store
        .get_fixture_marker(scenario.media_id, Some(1), Some(1))
        .unwrap()
        .unwrap();
    assert_eq!(after.intro_start_ms, old.intro_start_ms);
    assert_eq!(after.intro_end_ms, old.intro_end_ms);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncertain_fullwindow_refresh_preserves_previous_marker_and_reason() {
    assert_uncertain_refresh_preserves_previous("full_window").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncertain_adaptive_refresh_preserves_previous_marker_and_reason() {
    assert_uncertain_refresh_preserves_previous("adaptive").await;
}

async fn assert_ordinary_uncertainty_waits_for_explicit_refresh(mode: &str) {
    use api::ScrapeStoreExt;
    let scenario = scenario().await;
    let mut config = scenario.store.get_scrape_config().unwrap().setting;
    config.fingerprint_sampling_mode = Some(mode.into());
    scenario.store.save_scrape_config(&config).unwrap();
    let old = store::StoredFileMarker {
        intro_start_ms: Some(11_000),
        intro_end_ms: Some(80_000),
        outro_start_ms: None,
        outro_end_ms: None,
        source: "fingerprint".into(),
        locked: false,
        updated_at: 1,
        ..store::test_support::fixture_marker(
            &scenario.store,
            scenario.media_id,
            domain::UnitKey::new(1, 1),
        )
    };
    scenario.store.put_fixture_marker(&old).unwrap();
    for row in &scenario.ledgers {
        scenario
            .store
            .put_cached_chapters(
                &row.file.file_id.to_string(),
                &[marker::ChapterMarker {
                    start_ms: 20_000,
                    end_ms: 95_000,
                    title: Some("Source opening".into()),
                    marker_type: Some(marker::MarkerType::IntroStart),
                    synthetic: false,
                }],
            )
            .unwrap();
    }
    probe(&scenario).await;
    let row = &scenario.ledgers[0];
    let job = scenario
        .store
        .latest_probe_job_for_scope(&format!("ledger:{}", row.file.file_id))
        .unwrap()
        .unwrap();
    assert!(!job.is_active(), "sampling job must finish: {job:?}");
    let units = scenario.store.probe_job_units(&job.id).unwrap();
    let outcome: serde_json::Value = serde_json::from_str(
        units[0]
            .detection_outcome_json
            .as_deref()
            .expect("uncertainty must be durable"),
    )
    .unwrap();
    assert_eq!(outcome["status"], "uncertain");
    assert!(
        outcome["reason"]
            .as_str()
            .unwrap()
            .contains("verification_unresolved")
    );
    let after = scenario
        .store
        .get_fixture_marker(scenario.media_id, Some(1), Some(1))
        .unwrap()
        .unwrap();
    assert_eq!(
        (after.intro_start_ms, after.intro_end_ms),
        (old.intro_start_ms, old.intro_end_ms)
    );
    let result = scenario
        .manager
        .request_probe(
            row,
            api::probe_manager::policy::ProbeRequestOrigin::BackgroundRetry,
        )
        .unwrap();
    assert!(
        matches!(
            result,
            api::probe_manager::policy::ProbeRequestResult::Complete
        ),
        "same evidence must not cause automatic re-sampling: {result:?}"
    );
    assert_eq!(scenario.manager.dispatch_due(i64::MAX / 2, 8).unwrap(), 0);
    let refresh = ProbeManager::with_engines(
        scenario.store.clone(),
        Arc::new(FixedCandidate),
        Arc::new(FixedCandidate),
    )
    .unwrap();
    assert_eq!(
        refresh.enqueue_marker_refresh(vec![unit(row, true)]),
        1,
        "explicit refresh can re-analyze cached evidence"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_fullwindow_uncertainty_waits_for_explicit_refresh() {
    assert_ordinary_uncertainty_waits_for_explicit_refresh("full_window").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_adaptive_uncertainty_waits_for_explicit_refresh() {
    assert_ordinary_uncertainty_waits_for_explicit_refresh("adaptive").await;
}

mod current_duration {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct DurationChanged {
        store: Arc<store::Store>,
        rows: Vec<domain::FileCoverage>,
        changed: AtomicBool,
        absence: bool,
        duration_ms: Option<i64>,
    }
    impl FingerprintEngine for DurationChanged {
        fn compare_fingerprints(
            &self,
            first: &[u32],
            second: &[u32],
            min: f32,
            max: f32,
        ) -> marker::PairFingerprintDecision {
            let candidate = self.find_common_segment(first, second, min, max);
            if self.absence && (matches!(first[0], 1 | 101) || matches!(second[0], 1 | 101)) {
                marker::PairFingerprintDecision::NoMatch
            } else {
                marker::PairFingerprintDecision::Candidates(candidate.into_iter().collect())
            }
        }
        fn extract_at(
            &self,
            _: &std::path::Path,
            _: u32,
            _: u32,
            _: &marker::WorkControl,
        ) -> Result<Vec<u32>, String> {
            unreachable!("captures are retained")
        }
        fn find_common_segment(
            &self,
            first: &[u32],
            _: &[u32],
            _: f32,
            _: f32,
        ) -> Option<CommonSegment> {
            if !self.changed.swap(true, Ordering::SeqCst) {
                for row in &self.rows {
                    let id = row.file.file_id.to_string();
                    let tracks = self.store.get_file_meta(&id).unwrap().unwrap();
                    self.store
                        .put_file_meta_versioned(
                            &id,
                            &tracks,
                            Some(&row.file.version.source_version),
                            self.duration_ms,
                        )
                        .unwrap();
                }
            }
            let (start, end) = if first[0] < 100 {
                (30.0, 90.0)
            } else {
                (120.0, 180.0)
            };
            Some(CommonSegment {
                start1_sec: start,
                end1_sec: end,
                start2_sec: start,
                end2_sec: end,
                duration_sec: 60.0,
                score: 0.0,
            })
        }
    }

    async fn corrected_metadata(absence: bool, duration_ms: Option<i64>) {
        let mut s = scenario().await;
        s.manager.shutdown_workers().await.unwrap();
        let old = store::StoredFileMarker {
            intro_start_ms: Some(120_000),
            intro_end_ms: Some(180_000),
            outro_start_ms: Some(2_330_000),
            outro_end_ms: Some(2_390_000),
            source: "fingerprint".into(),
            locked: false,
            updated_at: 1,
            ..store::test_support::fixture_marker(&s.store, s.media_id, domain::UnitKey::new(1, 1))
        };
        s.store.put_fixture_marker(&old).unwrap();
        let old = s
            .store
            .get_fixture_marker(s.media_id, Some(1), Some(1))
            .unwrap()
            .unwrap();
        for (index, row) in s.ledgers.iter().enumerate() {
            let id = row.file.file_id.to_string();
            let mut cache = s.store.get_fingerprint_cache(&id).unwrap().unwrap();
            cache.intro.words = vec![index as u32 + 1, 10];
            cache.outro.as_mut().unwrap().words = vec![index as u32 + 101, 110];
            s.store.put_fingerprint_cache(&id, &cache).unwrap();
        }
        let before = s
            .ledgers
            .iter()
            .map(|row| {
                s.store
                    .get_fingerprint_cache(&row.file.file_id.to_string())
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let engine = Arc::new(DurationChanged {
            store: s.store.clone(),
            rows: s.ledgers.clone(),
            changed: AtomicBool::new(false),
            absence,
            duration_ms,
        });
        s.manager = Arc::new(
            ProbeManager::with_engines(s.store.clone(), engine.clone(), Arc::new(FixedCandidate))
                .unwrap(),
        );
        s.manager.set_clock(s.clock.clone());
        assert!(s.manager.try_start_workers());
        probe(&s).await;
        assert!(engine.changed.load(Ordering::SeqCst));
        for (row, cache) in s.ledgers.iter().zip(before) {
            assert_eq!(
                s.store
                    .get_fingerprint_cache(&row.file.file_id.to_string())
                    .unwrap(),
                cache
            );
        }
        let outcome = latest_outcome(&s);
        if duration_ms == Some(2_400_000) && absence {
            assert_eq!(outcome["status"], "verified", "{outcome}");
            assert!(
                s.store
                    .get_fixture_marker(s.media_id, Some(1), Some(1))
                    .unwrap()
                    .is_none()
            );
        } else {
            assert_eq!(outcome["status"], "partial", "{outcome}");
            assert_eq!(outcome["kinds"]["outro"]["status"], "uncertain");
            let after = s
                .store
                .get_fixture_marker(s.media_id, Some(1), Some(1))
                .unwrap()
                .unwrap();
            assert_eq!(
                (after.outro_start_ms, after.outro_end_ms),
                (old.outro_start_ms, old.outro_end_ms),
                "obsolete tail cannot publish or clear current Outro"
            );
            assert_eq!(
                (after.intro_start_ms, after.intro_end_ms),
                if absence {
                    (None, None)
                } else {
                    (Some(30_000), Some(90_000))
                }
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corrected_duration_only_rejects_old_tail_as_media_edge() {
        corrected_metadata(false, Some(2_410_000)).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corrected_duration_only_rejects_old_tail_as_complete_absence() {
        corrected_metadata(true, Some(2_410_000)).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_current_duration_cannot_borrow_cached_tail_edge() {
        corrected_metadata(true, None).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn current_complete_tail_can_still_clear_proven_absence() {
        corrected_metadata(true, Some(2_400_000)).await;
    }
}
mod final_lifecycle {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MeasuredCapture(AtomicBool);
    impl marker::FingerprintCaptureEngine for MeasuredCapture {
        fn capture_window(
            &self,
            request: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            if self.0.load(Ordering::SeqCst) && request.path.to_string_lossy().contains("S01E01") {
                return Err(marker::CaptureFailure {
                    kind: marker::CaptureFailureKind::Decode,
                    message: "controlled capture failure".into(),
                    metrics: marker::CaptureMetrics {
                        capture_process_ms: Some(7),
                        ..Default::default()
                    },
                });
            }
            FixedCandidate.capture_window(request)
        }
    }

    async fn terminal_refresh(s: &ProbeScenario) -> store::ProbeJob {
        refresh_with_capture_policy(s, false).await
    }
    async fn refresh_with_capture_policy(s: &ProbeScenario, recapture: bool) -> store::ProbeJob {
        assert_eq!(
            s.manager.enqueue_marker_refresh(
                s.ledgers
                    .iter()
                    .map(|row| {
                        let mut unit = unit(row, true);
                        unit.reuse_fingerprint_cache = !recapture;
                        unit
                    })
                    .collect()
            ),
            s.ledgers.len()
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(job) = s
                    .store
                    .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
                    .unwrap()
                    && !job.is_active()
                {
                    // The terminal DB commit precedes off-writer timing/log finalization.
                    tokio::task::yield_now().await;
                    return job;
                }
                advance_analysis(s);
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn analysis_terminal_jobs_retire_into_bounded_recent_timing_history() {
        let mut s = scenario().await;
        s.manager.shutdown_workers().await.unwrap();
        let capture = Arc::new(MeasuredCapture(AtomicBool::new(false)));
        s.manager = Arc::new(
            ProbeManager::with_engines(s.store.clone(), Arc::new(FixedCandidate), capture.clone())
                .unwrap(),
        );
        s.manager.set_clock(s.clock.clone());
        assert!(s.manager.try_start_workers());
        // An ordinary uncertain result must retire just like a verified refresh.
        for row in &s.ledgers {
            s.store
                .put_cached_chapters(
                    &row.file.file_id.to_string(),
                    &[marker::ChapterMarker {
                        start_ms: 20_000,
                        end_ms: 95_000,
                        title: None,
                        marker_type: Some(marker::MarkerType::IntroStart),
                        synthetic: false,
                    }],
                )
                .unwrap();
        }
        assert!(s.manager.enqueue(unit(&s.ledgers[0], false)));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if s.store
                    .latest_probe_job_for_scope(&format!("ledger:{}", s.ledgers[0].file.file_id))
                    .unwrap()
                    .is_some_and(|j| !j.is_active())
                {
                    break;
                }
                advance_analysis(&s);
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        let ordinary = s
            .store
            .latest_probe_job_for_scope(&format!("ledger:{}", s.ledgers[0].file.file_id))
            .unwrap()
            .unwrap();
        assert_eq!(latest_outcome(&s)["status"], "uncertain");
        let unresolved = terminal_refresh(&s).await;
        assert_eq!(unresolved.status, "succeeded");
        assert!(
            s.manager
                .timing_snapshot(&ordinary.id)
                .unwrap()
                .raw_pairs_computed
                .is_some()
        );
        assert!(
            s.manager
                .timing_snapshot(&unresolved.id)
                .unwrap()
                .raw_pairs_computed
                .is_some()
        );
        capture.0.store(true, Ordering::SeqCst);
        let capture_failed = refresh_with_capture_policy(&s, true).await;
        assert_eq!(capture_failed.status, "failed");
        assert!(
            s.manager
                .timing_snapshot(&capture_failed.id)
                .unwrap()
                .capture_attempts
                .iter()
                .any(|a| !a.success)
        );
        capture.0.store(false, Ordering::SeqCst);
        for row in &s.ledgers {
            s.store
                .put_cached_chapters(&row.file.file_id.to_string(), &[])
                .unwrap();
        }
        let mut recent = String::new();
        for _ in 0..129 {
            let job = terminal_refresh(&s).await;
            assert_eq!(job.status, "succeeded", "{job:?}");
            recent = job.id;
        }
        s.manager.shutdown_workers().await.unwrap();
        assert!(
            s.manager
                .timing_snapshot(&recent)
                .unwrap()
                .raw_pairs_reused
                .is_some()
        );
        assert!(
            s.manager.timing_snapshot(&ordinary.id).is_none(),
            "old ordinary Analysis timing must leave active accounting and bounded recent history"
        );
        assert!(
            s.manager.timing_snapshot(&unresolved.id).is_none(),
            "uncertain Analysis refresh must also retire"
        );
        assert!(
            s.manager.timing_snapshot(&capture_failed.id).is_none(),
            "capture-failed refresh must also retire"
        );
    }
}
mod job_scope {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    async fn seed_adaptive_references(s: &ProbeScenario, mode: &str) {
        if mode == "adaptive" {
            assert_eq!(super::pair_cache::refresh(s).await.status, "succeeded");
            let target = &s.ledgers[0];
            s.store
                .delete_file_marker(target.file.file_id, target.units[0])
                .unwrap();
        }
    }

    fn seed_reference_markers(scenario: &ProbeScenario) -> Vec<store::StoredFileMarker> {
        scenario.ledgers[1..]
            .iter()
            .map(|row| {
                let marker = store::StoredFileMarker {
                    file_id: row.file.file_id,
                    version: row.file.version.clone(),
                    unit: row.units[0],
                    intro_start_ms: Some(7_000),
                    intro_end_ms: Some(77_000),
                    outro_start_ms: None,
                    outro_end_ms: None,
                    source: "previous_analysis".into(),
                    locked: false,
                    updated_at: 1,
                };
                scenario.store.put_fixture_marker(&marker).unwrap();
                scenario
                    .store
                    .get_file_marker(marker.file_id, marker.unit)
                    .unwrap()
                    .unwrap()
            })
            .collect()
    }

    async fn ordinary_publication_is_scoped(mode: &str) {
        use api::ScrapeStoreExt;
        let s = scenario().await;
        let mut config = s.store.get_scrape_config().unwrap().setting;
        config.fingerprint_sampling_mode = Some(mode.into());
        s.store.save_scrape_config(&config).unwrap();
        seed_adaptive_references(&s, mode).await;
        let previous = seed_reference_markers(&s);
        probe(&s).await;
        let target = &s.ledgers[0];
        let published = s
            .store
            .get_file_marker(target.file.file_id, target.units[0])
            .unwrap()
            .expect("the leased target must publish so the isolation assertion is meaningful");
        assert_eq!(
            (published.intro_start_ms, published.intro_end_ms),
            (Some(30_000), Some(90_000))
        );
        for marker in previous {
            assert_eq!(
                s.store
                    .get_file_marker(marker.file_id, marker.unit)
                    .unwrap(),
                Some(marker),
                "an independent comparison reference is outside the ordinary job write scope"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_fullwindow_does_not_publish_to_outside_job_references() {
        ordinary_publication_is_scoped("full_window").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_adaptive_does_not_publish_to_outside_job_references() {
        ordinary_publication_is_scoped("adaptive").await;
    }

    struct ChangeReference {
        row: domain::FileCoverage,
        changed: AtomicBool,
    }
    impl FingerprintEngine for ChangeReference {
        fn extract_at(
            &self,
            _: &std::path::Path,
            _: u32,
            _: u32,
            _: &marker::WorkControl,
        ) -> Result<Vec<u32>, String> {
            unreachable!("samples are cached or captured through the injected capture engine")
        }
        fn find_common_segment(
            &self,
            first: &[u32],
            second: &[u32],
            min: f32,
            max: f32,
        ) -> Option<CommonSegment> {
            if !self.changed.swap(true, Ordering::SeqCst) {
                std::fs::write(
                    &self.row.file.path,
                    "https://example.invalid/reference-replaced.mkv\n",
                )
                .unwrap();
            }
            FixedCandidate.find_common_segment(first, second, min, max)
        }
    }

    async fn ordinary_checks_reference_source(mode: &str) {
        use api::ScrapeStoreExt;
        let mut s = scenario().await;
        let mut config = s.store.get_scrape_config().unwrap().setting;
        config.fingerprint_sampling_mode = Some(mode.into());
        s.store.save_scrape_config(&config).unwrap();
        seed_adaptive_references(&s, mode).await;
        s.manager.shutdown_workers().await.unwrap();
        let engine = Arc::new(ChangeReference {
            row: s.ledgers[1].clone(),
            changed: AtomicBool::new(false),
        });
        s.manager = Arc::new(
            ProbeManager::with_engines(s.store.clone(), engine.clone(), Arc::new(FixedCandidate))
                .unwrap(),
        );
        s.manager.set_clock(s.clock.clone());
        let previous = seed_reference_markers(&s);
        assert!(s.manager.try_start_workers());
        assert!(s.manager.enqueue(unit(&s.ledgers[0], false)));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !engine.changed.load(Ordering::SeqCst) {
                advance_analysis(&s);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            loop {
                if s.store
                    .active_probe_unit_for_ledger(&s.ledgers[0].file.file_id.to_string())
                    .unwrap()
                    .is_some_and(|unit| unit.status == "queued")
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(engine.changed.load(Ordering::SeqCst));
        let target = &s.ledgers[0];
        assert!(
            s.store
                .get_file_marker(target.file.file_id, target.units[0])
                .unwrap()
                .is_none(),
            "changing an out-of-job reference must reject the leased target's result"
        );
        for marker in previous {
            assert_eq!(
                s.store
                    .get_file_marker(marker.file_id, marker.unit)
                    .unwrap(),
                Some(marker)
            );
        }
        let job = s
            .store
            .latest_probe_job_for_scope(&format!("ledger:{}", target.file.file_id))
            .unwrap()
            .unwrap();
        assert_ne!(
            job.status, "succeeded",
            "a stale comparison cannot be reported as published"
        );
        finish_probe(&s).await;
        assert_eq!(
            latest_outcome(&s)["status"],
            "verified",
            "surviving independent references can publish a fresh result"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_fullwindow_rejects_changed_outside_job_reference() {
        ordinary_checks_reference_source("full_window").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_adaptive_rejects_changed_outside_job_reference() {
        ordinary_checks_reference_source("adaptive").await;
    }
}
mod pair_cache {
    use super::*;

    fn publication_snapshot(s: &ProbeScenario, job: &store::ProbeJob) -> serde_json::Value {
        let units = s.store.probe_job_units(&job.id).unwrap();
        let files = s.ledgers.iter().map(|row| {
            let id = row.file.file_id.to_string();
            let marker = s.store.get_file_marker(row.file.file_id, row.units[0]).unwrap().unwrap();
            let unit = units.iter().find(|u| u.ledger_id == id).unwrap();
            let outcome = unit.detection_outcome_json.as_deref().map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap());
            serde_json::json!({
                "file_id": id, "unit": row.units[0], "source": marker.source, "locked": marker.locked,
                "intro": [marker.intro_start_ms, marker.intro_end_ms],
                "outro": [marker.outro_start_ms, marker.outro_end_ms],
                "chapters": s.store.get_cached_chapters(&id).unwrap(), "outcome": outcome,
            })
        }).collect::<Vec<_>>();
        serde_json::json!({"status": job.status, "completed": job.completed, "failed": job.failed, "files": files})
    }

    async fn assert_cached_and_uncached_publication(mode: &str) {
        use api::ScrapeStoreExt;
        let mut s = scenario().await;
        let mut config = s.store.get_scrape_config().unwrap().setting;
        config.fingerprint_sampling_mode = Some(mode.into());
        s.store.save_scrape_config(&config).unwrap();
        s.manager.shutdown_workers().await.unwrap();
        let mut snapshots = Vec::new();
        let mut contexts = Vec::new();
        for (max_pairs, max_bytes) in [(10_000, 32 * 1024 * 1024), (0, 0)] {
            let session = Arc::new(marker::matcher::session::SeasonMatchSession::new(
                Arc::new(FixedCandidate),
                max_pairs,
                max_bytes,
            ));
            s.manager = Arc::new(
                ProbeManager::with_comparison_session(
                    s.store.clone(),
                    session,
                    Arc::new(FixedCandidate),
                )
                .unwrap(),
            );
            s.manager.set_clock(s.clock.clone());
            assert!(s.manager.try_start_workers());
            let job = refresh(&s).await;
            assert_eq!(job.status, "succeeded", "{mode}: {job:?}");
            snapshots.push(publication_snapshot(&s, &job));
            let row = s
                .store
                .file_coverage_by_id(s.ledgers[0].file.file_id)
                .unwrap()
                .unwrap();
            let policy = marker::SamplingPolicy::default();
            contexts.push(
                s.store
                    .prepare_probe_analysis(&store::ProbeAnalysisRequest {
                        dispatch: store::ProbeDispatchId {
                            job_id: job.id.clone(),
                            ledger_id: row.file.file_id.to_string(),
                            stage: store::ProbeDispatchStage::Analysis,
                        },
                        target: row,
                        season: 1,
                        sampling_mode: mode.into(),
                        analysis_policy_key: api::fingerprint_job::analysis_policy_key(&policy),
                        analysis_policy_json: serde_json::to_string(&policy).unwrap(),
                        capture_context_key: String::new(),
                        required_kinds: vec![],
                        selected_audio_index: None,
                    })
                    .unwrap()
                    .context()
                    .clone(),
            );
            let work = s.manager.timing_snapshot(&job.id).unwrap();
            assert!(work.raw_pairs_computed.unwrap() > 0);
            if max_pairs == 0 {
                assert_eq!(work.raw_pairs_reused, Some(0));
            } else {
                assert!(work.raw_pairs_reused.unwrap() > 0);
            }
            s.manager.shutdown_workers().await.unwrap();
        }
        assert_eq!(
            contexts[0], contexts[1],
            "identical capture reuse must retain semantic input context"
        );
        assert_eq!(
            snapshots[0], snapshots[1],
            "{mode}: raw cache must not alter durable file outputs"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fullwindow_cache_on_and_off_publish_identical_file_results() {
        assert_cached_and_uncached_publication("full_window").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adaptive_cache_on_and_off_publish_identical_file_results() {
        assert_cached_and_uncached_publication("adaptive").await;
    }

    async fn ordinary(s: &ProbeScenario) -> store::ProbeJob {
        let row = &s.ledgers[0];
        assert!(s.manager.enqueue(unit(row, false)));
        let completed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let job = s
                    .store
                    .latest_probe_job_for_scope(&format!("ledger:{}", row.file.file_id))
                    .unwrap()
                    .unwrap();
                if !job.is_active() && !s.manager.holds_dispatch_id(&row.file.file_id.to_string()) {
                    return job;
                }
                advance_analysis(s);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        match completed {
            Ok(job) => job,
            Err(error) => {
                report_completion_timeout(s, "ordinary").await;
                panic!("ordinary completion timed out: {error}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changed_reference_timeline_cannot_reuse_an_old_derived_season_decision() {
        let s = scenario().await;
        // Keep exactly two independent references: invalidating either one must
        // remove the support needed for a verified target, even with warm raw pairs.
        for row in &s.ledgers[3..] {
            s.store
                .delete_ledger_path(row.file.path.to_str().unwrap())
                .unwrap();
            std::fs::remove_file(&row.file.path).unwrap();
        }
        ordinary(&s).await;
        let before = s
            .store
            .get_fixture_marker(s.media_id, Some(1), Some(1))
            .unwrap()
            .unwrap();
        let reference = s.ledgers[1].file.file_id.to_string();
        let mut cache = s.store.get_fingerprint_cache(&reference).unwrap().unwrap();
        cache.intro.metrics.pcm_timeline =
            marker::PcmTimeline::Invalid("observed_discontinuity".into());
        s.store.put_fingerprint_cache(&reference, &cache).unwrap();
        let changed = ordinary(&s).await;
        let units = s.store.probe_job_units(&changed.id).unwrap();
        assert!(
            units[0].detection_outcome_json.is_some(),
            "changed reference chronology must trigger current verification and a persisted typed outcome"
        );
        let outcome: serde_json::Value =
            serde_json::from_str(units[0].detection_outcome_json.as_deref().unwrap()).unwrap();
        assert_eq!(outcome["status"], "partial");
        assert_eq!(outcome["kinds"]["intro"]["status"], "uncertain");
        assert_eq!(outcome["kinds"]["outro"]["status"], "verified");
        assert!(
            outcome["reason"]
                .as_str()
                .unwrap()
                .contains("verification_unresolved")
        );
        let work = s.manager.timing_snapshot(&changed.id).unwrap();
        assert_eq!(work.raw_pairs_computed, Some(0));
        assert!(work.raw_pairs_reused.unwrap() > 0);
        let after = s
            .store
            .get_fixture_marker(s.media_id, Some(1), Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(
            (after.intro_start_ms, after.intro_end_ms),
            (before.intro_start_ms, before.intro_end_ms)
        );
        s.manager.shutdown_workers().await.unwrap();
    }

    pub(super) async fn refresh(s: &ProbeScenario) -> store::ProbeJob {
        assert_eq!(
            s.manager.enqueue_marker_refresh_with_policy(
                s.ledgers.iter().map(|r| unit(r, true)).collect(),
                api::fingerprint_job::CapturePolicy::ReuseValid
            ),
            s.ledgers.len()
        );
        let completed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(job) = s
                    .store
                    .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
                    .unwrap()
                    && !job.is_active()
                    && s.ledgers
                        .iter()
                        .all(|r| !s.manager.holds_dispatch_id(&r.file.file_id.to_string()))
                {
                    return job;
                }
                advance_analysis(s);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        match completed {
            Ok(job) => job,
            Err(error) => {
                report_completion_timeout(s, "marker_refresh").await;
                panic!("marker refresh completion timed out: {error}");
            }
        }
    }

    async fn report_completion_timeout(s: &ProbeScenario, phase: &str) {
        eprintln!(
            "probe timeout: phase={phase} clock_ms={} workers={} queued_dispatch={}",
            s.clock.now_ms(),
            s.manager.worker_count(),
            s.manager.queued_ledger_count(),
        );
        let latest = if phase == "marker_refresh" {
            s.store
                .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
        } else {
            s.store
                .latest_probe_job_for_scope(&format!("ledger:{}", s.ledgers[0].file.file_id))
        };
        match latest {
            Ok(Some(job)) => {
                eprintln!(
                    "probe timeout job: id={} status={} completed={} total={} failed={} started_at_ms={:?} finished_at_ms={:?}",
                    job.id,
                    job.status,
                    job.completed,
                    job.total,
                    job.failed,
                    job.started_at_ms,
                    job.finished_at_ms,
                );
                let units = s.store.probe_job_units(&job.id).map(|units| {
                    units
                        .into_iter()
                        .map(|unit| (unit.ledger_id, unit.status, unit.stage))
                        .collect::<Vec<_>>()
                });
                eprintln!("probe timeout units: {units:?}");
            }
            missing => eprintln!("probe timeout job lookup: {missing:?}"),
        }
        eprintln!(
            "probe timeout analysis_queue: {:?}",
            s.store.pending_probe_analysis_keys(None, 16),
        );
        let held = s
            .ledgers
            .iter()
            .map(|row| row.file.file_id.to_string())
            .filter(|id| s.manager.holds_dispatch_id(id))
            .collect::<Vec<_>>();
        eprintln!("probe timeout held_dispatch_ids: {held:?}");
        let libraries = s
            .ledgers
            .iter()
            .map(|row| row.file.library_id.to_string())
            .collect::<std::collections::BTreeSet<_>>();
        for library in libraries {
            eprintln!(
                "probe timeout Library: id={library} lifecycle={:?}",
                s.store.library_lifecycle_state(&library),
            );
        }
        eprintln!(
            "probe timeout worker_shutdown: {:?}",
            s.manager.shutdown_workers().await,
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn manager_reuses_raw_work_across_jobs_but_reviews_changed_chapters() {
        let s = scenario().await;
        let cold = refresh(&s).await;
        assert_eq!(cold.status, "succeeded");
        let cold_work = s.manager.timing_snapshot(&cold.id).unwrap();
        assert_eq!(cold_work.raw_pairs_computed, Some(112));
        assert!(cold_work.raw_pairs_reused.unwrap() >= 56);
        let before = s
            .store
            .get_fixture_marker(s.media_id, Some(1), Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(
            (before.intro_start_ms, before.intro_end_ms),
            (Some(30_000), Some(90_000))
        );
        let warm = refresh(&s).await;
        assert_eq!(warm.status, "succeeded");
        let warm_work = s.manager.timing_snapshot(&warm.id).unwrap();
        assert_eq!(warm_work.raw_pairs_computed, Some(0));
        assert_eq!(warm_work.stage_totals.compare, Some(0));
        assert!(warm_work.raw_pairs_reused.unwrap() >= 168);
        let same = s
            .store
            .get_fixture_marker(s.media_id, Some(1), Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(
            (same.intro_start_ms, same.intro_end_ms),
            (before.intro_start_ms, before.intro_end_ms)
        );
        // A source chapter without corroborating audio makes this target unresolved.
        // Warm raw evidence must not authorize a fresh publication or erase its old cut.
        s.store
            .put_cached_chapters(
                &s.ledgers[0].file.file_id.to_string(),
                &[marker::ChapterMarker {
                    start_ms: 31_000,
                    end_ms: 89_000,
                    title: Some("source chapter".into()),
                    marker_type: None,
                    synthetic: false,
                }],
            )
            .unwrap();
        let changed = refresh(&s).await;
        assert_eq!(changed.status, "succeeded");
        let outcome = latest_outcome(&s);
        assert_eq!(outcome["status"], "uncertain");
        assert!(
            outcome["reason"]
                .as_str()
                .unwrap()
                .contains("verification_unresolved")
        );
        let changed_work = s.manager.timing_snapshot(&changed.id).unwrap();
        assert_eq!(changed_work.raw_pairs_computed, Some(0));
        assert!(changed_work.raw_pairs_reused.unwrap() >= 168);
        let after = s
            .store
            .get_fixture_marker(s.media_id, Some(1), Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(
            (after.intro_start_ms, after.intro_end_ms),
            (before.intro_start_ms, before.intro_end_ms)
        );
        s.manager.shutdown_workers().await.unwrap();
    }
}
mod reader_pressure {
    use super::*;
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct PressureMatcher(Arc<AtomicBool>);
    impl FingerprintEngine for PressureMatcher {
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
            self.0.store(true, Ordering::SeqCst);
            FixedCandidate.find_common_segment(a, b, min, max)
        }
    }
    struct MeasuredRms {
        armed: Arc<AtomicBool>,
        fail: Arc<AtomicBool>,
    }
    impl marker::FingerprintCaptureEngine for MeasuredRms {
        fn capture_window(
            &self,
            request: &marker::CaptureRequest,
        ) -> Result<marker::CapturedFingerprint, marker::CaptureFailure> {
            let mut capture = FixedCandidate.capture_window(request)?;
            capture.metrics.pcm_frame_ms = 20;
            capture.metrics.pcm_rms_dbfs_milli = vec![-20_000; 9000];
            if self.fail.load(Ordering::SeqCst) {
                self.armed.store(true, Ordering::SeqCst);
                return Err(marker::CaptureFailure {
                    kind: marker::CaptureFailureKind::Decode,
                    message: "controlled capture failure".into(),
                    metrics: capture.metrics,
                });
            }
            Ok(capture)
        }
    }

    fn exhaust_at_terminal_commit(
        store: &store::Store,
        armed: Arc<AtomicBool>,
        held: Arc<Mutex<Vec<store::ReaderLease>>>,
    ) {
        let pool = store.reader_pool(store::Db::Library);
        // Prewarm outside the writer; hooks only withdraw an admitted idle lease.
        drop(pool.checkout(std::time::Duration::from_secs(1)).unwrap());
        let changed = Arc::new(AtomicBool::new(false));
        store
            .with_writer(store::Db::Library, |db| {
                let observed = changed.clone();
                let ready = armed.clone();
                db.update_hook(Some(move |_, _: &str, table: &str, _| {
                    if table == "probe_jobs" && ready.load(Ordering::SeqCst) {
                        observed.store(true, Ordering::SeqCst);
                    }
                }));
                db.commit_hook(Some(move || {
                    if changed.swap(false, Ordering::SeqCst)
                        && armed.swap(false, Ordering::SeqCst)
                        && let Ok(lease) = pool.checkout(std::time::Duration::from_secs(1))
                    {
                        held.lock().push(lease);
                    }
                    false
                }));
                Ok(())
            })
            .unwrap();
    }
    fn remove_pressure(store: &store::Store, held: &Mutex<Vec<store::ReaderLease>>) {
        held.lock().clear();
        store
            .with_writer(store::Db::Library, |db| {
                db.commit_hook(None::<fn() -> bool>);
                db.update_hook(None::<fn(rusqlite::hooks::Action, &str, &str, i64)>);
                Ok(())
            })
            .unwrap();
    }
    async fn terminal(s: &ProbeScenario, observer: &store::Store) -> store::ProbeJob {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if let Some(job) = observer
                    .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
                    .unwrap()
                    && !job.is_active()
                {
                    return job;
                }
                s.clock.set(s.clock.now_ms() + 2_000);
                s.manager.wake_dispatch();
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap()
    }
    async fn age_history(s: &ProbeScenario, observer: &store::Store) {
        for _ in 0..129 {
            assert_eq!(
                s.manager.enqueue_marker_refresh_with_policy(
                    vec![unit(&s.ledgers[0], true)],
                    api::fingerprint_job::CapturePolicy::ReuseValid
                ),
                1
            );
            assert_eq!(terminal(s, observer).await.status, "succeeded");
        }
    }
    async fn pressure_case(failure: bool) {
        let mut s = scenario().await;
        s.manager.shutdown_workers().await.unwrap();
        let observer = store::Store::open(s.tmp.path()).unwrap();
        s.store
            .configure_reader_pool_size(store::Db::Library, std::num::NonZeroUsize::new(1).unwrap())
            .unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let held = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(failure));
        exhaust_at_terminal_commit(&s.store, armed.clone(), held.clone());
        s.manager = Arc::new(
            ProbeManager::with_engines(
                s.store.clone(),
                Arc::new(PressureMatcher(armed.clone())),
                Arc::new(MeasuredRms {
                    armed,
                    fail: fail.clone(),
                }),
            )
            .unwrap(),
        );
        s.manager.set_clock(s.clock.clone());
        assert!(s.manager.try_start_workers());
        assert_eq!(
            s.manager
                .enqueue_marker_refresh(vec![unit(&s.ledgers[0], true)]),
            1
        );
        let job = terminal(&s, &observer).await;
        assert_eq!(job.status, if failure { "failed" } else { "succeeded" });
        assert_eq!(
            held.lock().len(),
            1,
            "pressure must cover the terminal commit"
        );
        // Independent readers observe completion while the manager's read admission
        // expires at its existing five-second bound. No durable work is rerun.
        tokio::time::sleep(std::time::Duration::from_millis(5_300)).await;
        remove_pressure(&s.store, &held);
        let recent = s.manager.timing_snapshot(&job.id).unwrap();
        assert!(
            !recent.persisted_attempts_complete,
            "unread persisted counters remain explicitly unknown"
        );
        assert_eq!(recent.capture_attempts.len(), if failure { 1 } else { 2 });
        assert!(recent.capture_attempts.iter().all(|attempt| {
            attempt.metrics["pcm_rms_dbfs_milli"]
                .as_array()
                .is_some_and(|rms| !rms.is_empty())
        }));
        let id = s.ledgers[0].file.file_id.to_string();
        let captured = s.store.get_fingerprint_cache(&id).unwrap();
        fail.store(false, Ordering::SeqCst);
        age_history(&s, &observer).await;
        s.manager.shutdown_workers().await.unwrap();
        assert_eq!(
            s.store.get_fingerprint_cache(&id).unwrap(),
            captured,
            "postcommit pressure must not rerun captured work or restamp its owner"
        );
        assert!(
            s.manager.timing_snapshot(&job.id).is_none(),
            "postcommit read failure must not strand RMS in active accounting beyond bounded history"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_analysis_retires_measured_payload_even_when_postcommit_readers_fail() {
        pressure_case(false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn older_terminal_completion_keeps_owned_fact_when_postcommit_readers_fail() {
        pressure_case(true).await;
    }
}
#[path = "marker_boundary_publication/review_regressions.rs"]
mod review_regressions;
