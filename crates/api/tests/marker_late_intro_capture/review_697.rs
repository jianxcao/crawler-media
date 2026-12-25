use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_697_legacy_window() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, None).await;
    *engine.fault.lock().unwrap() = Some("first_io");
    let job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let intro = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .unwrap_or_else(|| panic!("no intro failure: {failed:?} job={}", job.status));
    let key = intro.key.clone();
    assert_eq!(intro.failure_count, 1);

    for row in &s.ledgers {
        let id = row.file.file_id.to_string();
        let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        s.store
            .put_file_meta_versioned(
                &id,
                &tracks,
                Some(&row.file.version.source_version),
                Some(150_000),
            )
            .unwrap();
    }
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1000);
    let n = s.dispatch_due();
    let row = &s.ledgers[0];
    assert!(
        n > 0,
        "no dispatch, detail={:?}, auto={:?}",
        s.manager.request_probe(row, ProbeRequestOrigin::Detail),
        s.manager.enqueue_auto_fingerprint_for_file(row)
    );
    let wait_res = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let all_done = s.ledgers.iter().all(|row| {
                let id = row.file.file_id.to_string();
                match s.store.latest_probe_job_for_ledger(&id).unwrap() {
                    Some(job) => !s.store.get_probe_job(&job).unwrap().unwrap().is_active(),
                    None => true,
                }
            });
            if all_done {
                break;
            }
            s.clock.set(s.clock.now_ms() + 2_000);
            s.manager.wake_dispatch();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    if wait_res.is_err() {
        let jid = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        let job = s.store.get_probe_job(&jid).unwrap();
        let units = s.store.probe_job_units(&jid).unwrap();
        let stage = s.store.get_probe_stage(&key).unwrap();
        panic!("timeout waiting for job: job={job:?} units={units:?} stage={stage:?}");
    }
    let requests = engine.requests.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .any(|(_, w)| w.start_ms == 0 && w.end_ms == 150_000),
        "expected retried target file to capture 0..150s window, got {requests:?}"
    );
    for row in &s.ledgers {
        let id = s
            .store
            .latest_probe_job_for_ledger(&row.file.file_id.to_string())
            .unwrap()
            .unwrap();
        let job = s.store.get_probe_job(&id).unwrap().unwrap();
        let units = s.store.probe_job_units(&id).unwrap();
        assert_ne!(
            job.status, "failed",
            "status={}, units={units:?}",
            job.status
        );
    }
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_697_audio_retry() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, Some(2_400_000)).await;
    for row in &s.ledgers {
        let id = row.file.file_id.to_string();
        let mut tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        tracks.audio[0].is_default = false;
        let mut other = tracks.audio[0].clone();
        other.stream_index = Some(1);
        other.is_default = true;
        other.capture_source.as_mut().unwrap().audio_stream_index = 1;
        tracks.audio.push(other);
        s.store
            .put_file_meta_versioned(
                &id,
                &tracks,
                Some(&row.file.version.source_version),
                Some(2_400_000),
            )
            .unwrap();
        s.manager.select_capture_audio(row.file.path.clone(), 0);
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("second_io");
    let job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let intro = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .unwrap_or_else(|| panic!("no intro failure: {failed:?} job={}", job.status));
    let key = intro.key.clone();
    assert_eq!(intro.failure_count, 1);

    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due - 1_000);
    assert_eq!(s.dispatch_due(), 0, "retry must not dispatch at 59s");

    engine.requests.lock().unwrap().clear();
    *engine.fault.lock().unwrap() = None;
    s.set_time_ms(due + 1_000);
    let queued = s.dispatch_due();
    let state = s.store.get_probe_stage(&key).unwrap();
    assert!(
        queued > 0,
        "retry disappeared: queued={queued} stage={state:?}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let published = s.ledgers.iter().all(|row| {
                s.store
                    .get_file_marker(row.file.file_id, row.units[0])
                    .unwrap()
                    .is_some_and(|m| {
                        m.intro_start_ms == Some(330_000) && m.intro_end_ms == Some(410_000)
                    })
            });
            if published {
                break;
            }
            s.clock.set(s.clock.now_ms() + 2_000);
            s.manager.wake_dispatch();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let id = s
            .store
            .latest_probe_job_for_ledger(&key.ledger_id)
            .unwrap()
            .unwrap();
        panic!(
            "requests={:?}, units={:?}",
            engine.requests.lock().unwrap(),
            s.store.probe_job_units(&id).unwrap()
        );
    });
    let requests = engine.requests.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .any(|(_, w)| w.start_ms == 120_000 && w.end_ms == 420_000),
        "expected retry to request 120..420s window, got {requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|(_, w)| w.start_ms == 0 && w.end_ms == 180_000),
        "initial 0..180s window must stay valid without recapture, got {requests:?}"
    );
    for row in &s.ledgers {
        let m = s
            .store
            .get_file_marker(row.file.file_id, row.units[0])
            .unwrap()
            .unwrap();
        assert_eq!(m.outro_start_ms, None, "outro must remain untouched");
    }
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_697_valid_and_outdated_outro_sample_reuse() {
    let (s, engine) = scenario(1, 330_000, 410_000, Some(2_400_000)).await;
    let row = &s.ledgers[0];
    let src = crate::support::fixture_source();
    let profile_key = api::fingerprint_job::capture_profile_key(
        &api::fingerprint_job::profile_for_source(Some(&src)),
    );
    evidence::put_sample(
        &s,
        row,
        "valid-intro",
        marker::SampleWindow::new(0, 180_000),
        "j0",
    );
    let outro_win = marker::SampleWindow::new(1_620_000, 1_800_000);
    let capture = crate::support::fixture_capture_window(outro_win.clone(), vec![1, 2, 3, 4]);
    let att = store::StoredFingerprintAttempt {
        attempt_id: "att-old-outro".into(),
        job_id: "j0".into(),
        ledger_id: row.file.file_id.to_string(),
        kind: "outro".into(),
        window_start_ms: outro_win.start_ms,
        window_end_ms: outro_win.end_ms,
        phase: "full_window".into(),
        started_at_ms: 1,
        finished_at_ms: Some(2),
        status: "succeeded".into(),
        error_kind: None,
        metrics_json: "{}".into(),
    };
    s.store.begin_fingerprint_attempt(&att).unwrap();
    s.store
        .complete_fingerprint_attempt(
            &att,
            Some(&store::StoredFingerprintSample {
                sample_id: "stale-outro".into(),
                ledger_id: row.file.file_id.to_string(),
                source_version: row.file.version.source_version.clone(),
                capture_profile_key: profile_key.clone(),
                kind: "outro".into(),
                window_start_ms: outro_win.start_ms,
                window_end_ms: outro_win.end_ms,
                pcm_duration_ms: capture.pcm_duration_ms,
                fingerprint: capture.words,
                captured_job_id: "j0".into(),
                captured_at_ms: 2,
                metrics_json: serde_json::to_string(&capture.metrics).unwrap(),
            }),
        )
        .unwrap();
    let mk_req = |dur: i64| api::fingerprint_job::adaptive::EpisodeCaptureRequest {
        job_id: "j1".into(),
        row: row.clone(),
        source_version: row.file.version.source_version.clone(),
        media_duration_ms: Some(dur),
        audio_stream_index: Some(src.audio_stream_index),
        capture_profile_key: profile_key.clone(),
        policy: marker::SamplingPolicy::default(),
        capture_policy: api::fingerprint_job::adaptive::CapturePolicy::ReuseValid,
        templates: Default::default(),
        cost_summary: Default::default(),
    };
    // Valid 0..180s sample is reusable at 2400s.
    assert!(
        api::fingerprint_job::adaptive::find_reusable_sample(
            &s.store,
            &mk_req(2_400_000),
            marker::SegmentKind::Intro,
            &marker::SampleWindow::new(0, 180_000),
        )
        .is_some()
    );
    // Old 1620..1800s outro sample is NOT reusable after duration grew to 2400s.
    assert!(
        api::fingerprint_job::adaptive::find_reusable_sample(
            &s.store,
            &mk_req(2_400_000),
            marker::SegmentKind::Outro,
            &marker::SampleWindow::new(1_620_000, 1_800_000),
        )
        .is_none()
    );
    // Same sample IS reusable when duration is 1800s.
    assert!(
        api::fingerprint_job::adaptive::find_reusable_sample(
            &s.store,
            &mk_req(1_800_000),
            marker::SegmentKind::Outro,
            &marker::SampleWindow::new(1_620_000, 1_800_000),
        )
        .is_some()
    );
    drop(engine);
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_697_audio_selected_track_disappeared_never_mixes_default() {
    use api::probe_manager::clock::ProbeClock;
    let (mut s, engine) = scenario(3, 330_000, 410_000, Some(2_400_000)).await;
    for row in &s.ledgers {
        let id = row.file.file_id.to_string();
        let mut tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        tracks.audio[0].is_default = false;
        let mut other = tracks.audio[0].clone();
        other.stream_index = Some(1);
        other.is_default = true;
        other.capture_source.as_mut().unwrap().audio_stream_index = 1;
        tracks.audio.push(other);
        s.store
            .put_file_meta_versioned(
                &id,
                &tracks,
                Some(&row.file.version.source_version),
                Some(2_400_000),
            )
            .unwrap();
        s.manager.select_capture_audio(row.file.path.clone(), 0);
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("second_io");
    let _job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    assert!(!failed.is_empty());

    // Remove the explicitly selected track 0 so only default track 1 remains.
    for row in &s.ledgers {
        let id = row.file.file_id.to_string();
        let mut tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        tracks.audio.retain(|a| a.stream_index != Some(0));
        s.store
            .put_file_meta_versioned(
                &id,
                &tracks,
                Some(&row.file.version.source_version),
                Some(2_400_000),
            )
            .unwrap();
    }
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    let _ = s.dispatch_due();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    for row in &s.ledgers {
        assert!(
            s.store
                .get_file_marker(row.file.file_id, row.units[0])
                .unwrap()
                .is_none(),
            "disappeared explicit audio track must never mix or publish default track samples"
        );
    }
    s.manager.shutdown_workers().await.unwrap();
}

#[path = "review_0d.rs"]
mod review_0d;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_38_first_failed() {
    let (s, engine) = scenario(3, 330_000, 410_000, None).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("first_io");
    let job = run(&s).await;
    let id = s
        .store
        .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
        .unwrap()
        .unwrap();
    let units = s.store.probe_job_units(&id.id).unwrap();
    assert_eq!(units.len(), 3);
    assert!(
        units.iter().all(|u| u.status == "failed"),
        "{:?} {units:?}",
        job.status
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_38_outro_failure_with_intro() {
    let (s, engine) = scenario(1, 330_000, 410_000, Some(2_400_000)).await;
    let row = &s.ledgers[0];
    s.store
        .delete_fingerprint_cache(&row.file.file_id.to_string())
        .unwrap();
    evidence::put_sample(
        &s,
        row,
        "valid-intro-only",
        marker::SampleWindow::new(0, 180_000),
        "seed-job",
    );
    *engine.fault.lock().unwrap() = Some("outro_io");
    let job = run(&s).await;
    let id = s
        .store
        .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
        .unwrap()
        .unwrap();
    let units = s.store.probe_job_units(&id.id).unwrap();
    assert_eq!(units.len(), 1);
    assert_eq!(units[0].status, "partial", "{:?} {units:?}", job.status);
}
