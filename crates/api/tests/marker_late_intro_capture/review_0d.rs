use super::*;
use api::probe_manager::clock::ProbeClock;

async fn wait_ledgers_idle(s: &support::ProbeScenario, key: &store::ProbeStageKey) {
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
        let stage = s.store.get_probe_stage(key).unwrap();
        panic!("timeout waiting for job: job={job:?} units={units:?} stage={stage:?}");
    }
}

fn add_default_second_track(s: &support::ProbeScenario) {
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
        s.store.delete_fingerprint_cache(&id).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_0d_fourth_window() {
    let (mut s, engine) = scenario(3, -1, 0, Some(2_400_000)).await;
    for row in &s.ledgers {
        s.store
            .delete_fingerprint_cache(&row.file.file_id.to_string())
            .unwrap();
    }
    *engine.fault.lock().unwrap() = Some("third_io");
    let job = run(&s).await;
    let original = engine.requests.lock().unwrap().clone();
    for row in &s.ledgers {
        for (start, end) in [(0, 180_000), (120_000, 420_000), (300_000, 600_000)] {
            assert!(
                original
                    .iter()
                    .any(|(p, w)| std::path::Path::new(p) == row.file.path
                        && w.start_ms == start
                        && w.end_ms == end),
                "{original:?}"
            );
        }
    }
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
                Some(500_000),
            )
            .unwrap();
    }
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due + 1_000);
    let n = s.dispatch_due();
    let row = &s.ledgers[0];
    assert!(
        n > 0,
        "no dispatch, detail={:?}, auto={:?}",
        s.manager.request_probe(row, ProbeRequestOrigin::Detail),
        s.manager.enqueue_auto_fingerprint_for_file(row)
    );
    wait_ledgers_idle(&s, &key).await;
    let requests = engine.requests.lock().unwrap().clone();
    assert!(
        !requests
            .iter()
            .any(|(_, w)| w.start_ms == 300_000 && w.end_ms == 500_000),
        "unexpected fourth window: {requests:?}"
    );
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_0d_reference_audio() {
    retry_one_track(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_0d_reference_control() {
    retry_one_track(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_0d_reference_track_missing_excludes() {
    retry_one_track(false, true).await;
}

async fn retry_one_track(restore: bool, drop_ref_track: bool) {
    let (mut s, engine) = scenario(3, 330_000, 410_000, Some(2_400_000)).await;
    add_default_second_track(&s);
    *engine.fault.lock().unwrap() = Some("e01_io");
    let job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let intro = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .unwrap_or_else(|| panic!("no intro failure: {failed:?} job={}", job.status));
    let key = intro.key.clone();
    assert_eq!(intro.failure_count, 1);

    let initial = engine.requests.lock().unwrap().clone();
    for row in &s.ledgers {
        assert!(
            initial
                .iter()
                .any(|(p, w)| std::path::Path::new(p) == row.file.path
                    && w.start_ms == 120_000
                    && w.end_ms == 420_000),
            "{initial:?}"
        );
    }
    if drop_ref_track {
        for row in &s.ledgers {
            if row.file.file_id.to_string() != key.ledger_id {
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
        }
    }
    reopen_with_late(&mut s, &engine).await;
    if restore {
        for row in &s.ledgers {
            if row.file.file_id.to_string() != key.ledger_id {
                s.manager.select_capture_audio(row.file.path.clone(), 0);
            }
        }
    }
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
    if drop_ref_track {
        wait_ledgers_idle(&s, &key).await;
        for row in &s.ledgers {
            assert!(
                s.store
                    .get_file_marker(row.file.file_id, row.units[0])
                    .unwrap()
                    .is_none(),
                "reference with missing explicit track must be excluded, never mix default"
            );
        }
        s.manager.shutdown_workers().await.unwrap();
        return;
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let published = s
                .ledgers
                .iter()
                .filter(|r| r.file.file_id.to_string() == key.ledger_id)
                .all(|row| {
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
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_38_full_track_retry() {
    let (mut s, engine) = scenario(1, 330_000, 410_000, Some(2_400_000)).await;
    add_default_second_track(&s);
    s.store
        .save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
    *engine.fault.lock().unwrap() = Some("first_io");
    let job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let intro = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .unwrap_or_else(|| panic!("missing failure {job:?} {failed:?}"));
    assert_eq!(
        intro
            .retry_target
            .as_ref()
            .and_then(|t| t.selected_audio_index),
        Some(0),
        "full-window retry target must persist selected_audio_index: {intro:?}"
    );
    reopen_with_late(&mut s, &engine).await;
    s.set_time_ms(due - 1_000);
    assert_eq!(s.dispatch_due(), 0, "must not dispatch before due");
    engine.requests.lock().unwrap().clear();
    *engine.fault.lock().unwrap() = None;
    s.set_time_ms(due + 1_000);
    let n = s.dispatch_due();
    assert!(
        n > 0,
        "retry lost: {:?} old={intro:?}",
        s.store.get_probe_stage(&intro.key).unwrap()
    );
    wait_ledgers_idle(&s, &intro.key).await;
    let requests = engine.requests.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .any(|(_, w)| w.start_ms == 0 && w.end_ms == 180_000),
        "expected retry of full intro window, got {requests:?}"
    );
    s.manager.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_38_serial_audio_retry() {
    serial_audio(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_38_serial_control() {
    serial_audio(true).await;
}

async fn serial_audio(restore: bool) {
    let (mut s, engine) = scenario(3, 330_000, 410_000, Some(2_400_000)).await;
    add_default_second_track(&s);
    *engine.fault.lock().unwrap() = Some("second_io");
    let _ = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let key = failed
        .iter()
        .find(|st| st.key.stage == store::ProbeStage::Intro)
        .unwrap()
        .key
        .clone();
    reopen_with_late(&mut s, &engine).await;
    *engine.fault.lock().unwrap() = None;
    engine.requests.lock().unwrap().clear();
    s.set_time_ms(due + 1_000);
    if restore {
        for row in &s.ledgers {
            s.manager.select_capture_audio(row.file.path.clone(), 0);
        }
    }
    for _ in 0..3 {
        assert_eq!(s.manager.dispatch_due(s.clock.now_ms(), 1).unwrap(), 1);
        wait_ledgers_idle(&s, &key).await;
    }
    s.manager.shutdown_workers().await.unwrap();
    let requests = engine.requests.lock().unwrap().clone();
    assert_eq!(
        requests
            .iter()
            .filter(|(_, w)| w.start_ms == 120_000)
            .count(),
        3
    );
    let markers: Vec<_> = s
        .ledgers
        .iter()
        .map(|row| {
            s.store
                .get_file_marker(row.file.file_id, row.units[0])
                .unwrap()
                .map(|m| (m.intro_start_ms, m.intro_end_ms))
        })
        .collect();
    assert!(
        markers.contains(&Some((Some(330_000), Some(410_000)))),
        "no publication even after third retry: {markers:?} requests={requests:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_38_serial_audio_rejects_mismatches_and_bare_json() {
    for mismatch in ["bare_json", "source", "season", "policy"] {
        let (mut s, engine) = scenario(3, 330_000, 410_000, Some(2_400_000)).await;
        add_default_second_track(&s);
        *engine.fault.lock().unwrap() = Some("e01_io");
        let job = run(&s).await;
        let due = s.clock.now_ms() + 60_000;
        let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
        let intro = failed
            .iter()
            .find(|st| st.key.stage == store::ProbeStage::Intro)
            .unwrap();
        let key = intro.key.clone();
        // Wait for e02/e03 to have saved reference_audio_json on the original refresh job.
        for row in &s.ledgers {
            let fid = row.file.file_id.to_string();
            if fid == key.ledger_id {
                continue;
            }
            let saved = s
                .store
                .probe_reference_audio(&job.id, &fid)
                .unwrap()
                .expect("reference audio should be retained on original refresh unit");
            let mutated = match mismatch {
                "bare_json" => "0".to_string(),
                "source" => {
                    let mut v = saved;
                    v.file_version.source_version.push_str("-replaced");
                    serde_json::to_string(&v).unwrap()
                }
                "season" => {
                    let mut v = saved;
                    v.season = 99;
                    serde_json::to_string(&v).unwrap()
                }
                "policy" => {
                    let mut v = saved;
                    v.analysis_policy_key = "other-policy".into();
                    serde_json::to_string(&v).unwrap()
                }
                _ => unreachable!(),
            };
            let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
            db.execute(
                "UPDATE probe_job_units SET reference_audio_json = ?3
                 WHERE job_id = ?1 AND file_id = ?2",
                rusqlite::params![&job.id, &fid, mutated],
            )
            .unwrap();
            if mismatch == "bare_json" {
                assert!(
                    s.store
                        .probe_reference_audio(&job.id, &fid)
                        .unwrap()
                        .is_none()
                );
            }
        }
        reopen_with_late(&mut s, &engine).await;
        *engine.fault.lock().unwrap() = None;
        s.set_time_ms(due + 1_000);
        assert_eq!(s.dispatch_due(), 1);
        wait_ledgers_idle(&s, &key).await;
        for row in &s.ledgers {
            assert!(
                s.store
                    .get_file_marker(row.file.file_id, row.units[0])
                    .unwrap()
                    .is_none(),
                "mismatch={mismatch}: mismatched reference audio must never be inherited"
            );
        }
        s.manager.shutdown_workers().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_38_full_track_retry_outro_and_retire_cases() {
    // 1. Outro failure in full_window mode persists selected_audio_index=0 and retries.
    {
        let (mut s, engine) = scenario(1, 330_000, 410_000, Some(2_400_000)).await;
        add_default_second_track(&s);
        s.store
            .save_raw_scrape_settings(
                r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
            )
            .unwrap();
        *engine.fault.lock().unwrap() = Some("outro_io");
        let job = run(&s).await;
        let due = s.clock.now_ms() + 60_000;
        let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
        let outro = failed
            .iter()
            .find(|st| st.key.stage == store::ProbeStage::Outro)
            .unwrap_or_else(|| panic!("missing outro failure {job:?} {failed:?}"));
        assert_eq!(
            outro
                .retry_target
                .as_ref()
                .and_then(|t| t.selected_audio_index),
            Some(0)
        );
        reopen_with_late(&mut s, &engine).await;
        engine.requests.lock().unwrap().clear();
        *engine.fault.lock().unwrap() = None;
        s.set_time_ms(due + 1_000);
        assert!(s.dispatch_due() > 0);
        wait_ledgers_idle(&s, &outro.key).await;
        let requests = engine.requests.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .any(|(_, w)| w.start_ms == 2_220_000 && w.end_ms == 2_400_000),
            "expected full outro window retry, got {requests:?}"
        );
        s.manager.shutdown_workers().await.unwrap();
    }
    // 2. Transient unavailable keeps stage pending; user re-selected track retires it.
    {
        let (mut s, engine) = scenario(1, 330_000, 410_000, Some(2_400_000)).await;
        add_default_second_track(&s);
        s.store
            .save_raw_scrape_settings(
                r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
            )
            .unwrap();
        *engine.fault.lock().unwrap() = Some("first_io");
        let _ = run(&s).await;
        let due = s.clock.now_ms() + 60_000;
        let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
        let intro = failed
            .iter()
            .find(|st| st.key.stage == store::ProbeStage::Intro)
            .unwrap()
            .clone();
        reopen_with_late(&mut s, &engine).await;
        let path = s.ledgers[0].file.path.clone();
        let backup = path.with_extension("bak");
        std::fs::rename(&path, &backup).unwrap();
        s.set_time_ms(due + 1_000);
        assert_eq!(s.dispatch_due(), 0, "unavailable source must skip");
        assert!(
            s.store.get_probe_stage(&intro.key).unwrap().is_some(),
            "transient unavailable must preserve pending retry stage"
        );
        std::fs::rename(&backup, &path).unwrap();
        // User re-selects track 1 -> old track 0 target must retire.
        s.manager.select_capture_audio(path, 1);
        assert_eq!(s.dispatch_due(), 0);
        assert!(
            s.store.get_probe_stage(&intro.key).unwrap().is_none(),
            "re-selected track must retire superseded retry target"
        );
        s.manager.shutdown_workers().await.unwrap();
    }
    // 3. Replaced source version retires pending full-window target.
    {
        let (mut s, engine) = scenario(1, 330_000, 410_000, Some(2_400_000)).await;
        add_default_second_track(&s);
        s.store
            .save_raw_scrape_settings(
                r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
            )
            .unwrap();
        *engine.fault.lock().unwrap() = Some("first_io");
        let _ = run(&s).await;
        let due = s.clock.now_ms() + 60_000;
        let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
        let intro = failed
            .iter()
            .find(|st| st.key.stage == store::ProbeStage::Intro)
            .unwrap()
            .clone();
        let path = s.ledgers[0].file.path.clone();
        std::fs::write(&path, b"replaced-source-bytes-different-version").unwrap();
        reopen_with_late(&mut s, &engine).await;
        s.set_time_ms(due + 1_000);
        assert_eq!(s.dispatch_due(), 0);
        assert!(
            s.store.get_probe_stage(&intro.key).unwrap().is_none(),
            "replaced source must retire old full-window retry stage"
        );
        s.manager.shutdown_workers().await.unwrap();
    }
}

fn seed_full_window_sample(
    store: &store::Store,
    row: &domain::FileCoverage,
    audio_idx: usize,
    sample_id: &str,
    kind: &str,
    start_ms: i64,
    end_ms: i64,
) {
    let id = row.file.file_id.to_string();
    let src = store.get_file_meta(&id).unwrap().unwrap().audio[audio_idx]
        .capture_source
        .clone();
    let profile = api::fingerprint_job::profile_for_source(src.as_ref());
    let profile_key = api::fingerprint_job::capture_profile_key(&profile);
    let metrics = marker::CaptureMetrics {
        time_mapping_version: 3,
        pcm_frame_ms: 20,
        ffmpeg_exit_code: Some(0),
        audio_stream_index: src.as_ref().map(|s| s.audio_stream_index),
        source_facts: src,
        pcm_timeline: marker::PcmTimeline::Contiguous,
        contiguous_pcm_start_ms: Some(start_ms),
        ..Default::default()
    };
    let att = store::StoredFingerprintAttempt {
        attempt_id: format!("att-{sample_id}"),
        job_id: "previous".into(),
        ledger_id: id.clone(),
        kind: kind.into(),
        window_start_ms: start_ms,
        window_end_ms: end_ms,
        phase: "full_window".into(),
        started_at_ms: 1,
        finished_at_ms: Some(2),
        status: "succeeded".into(),
        error_kind: None,
        metrics_json: "{}".into(),
    };
    store.begin_fingerprint_attempt(&att).unwrap();
    store
        .complete_fingerprint_attempt(
            &att,
            Some(&store::StoredFingerprintSample {
                sample_id: sample_id.into(),
                ledger_id: id,
                source_version: row.file.version.source_version.clone(),
                capture_profile_key: profile_key,
                kind: kind.into(),
                window_start_ms: start_ms,
                window_end_ms: end_ms,
                pcm_duration_ms: Some(end_ms - start_ms),
                fingerprint: (1..=1400).collect(),
                captured_job_id: "previous".into(),
                captured_at_ms: 2,
                metrics_json: serde_json::to_string(&metrics).unwrap(),
            }),
        )
        .unwrap();
}

async fn setup_full_window_failure(
    fault: &'static str,
    samples: &[(&str, &str, i64, i64, usize)],
) -> (
    support::ProbeScenario,
    Arc<LateEngine>,
    store::ProbeStageState,
    i64,
) {
    let (mut s, engine) = scenario(1, 330_000, 410_000, Some(2_400_000)).await;
    add_default_second_track(&s);
    s.store
        .save_raw_scrape_settings(
            r#"{"fingerprint_sampling_mode":"full_window","fingerprint_duration_secs":180}"#,
        )
        .unwrap();
    for (sample_id, kind, start, end, audio_idx) in samples {
        seed_full_window_sample(
            &s.store,
            &s.ledgers[0],
            *audio_idx,
            sample_id,
            kind,
            *start,
            *end,
        );
    }
    *engine.fault.lock().unwrap() = Some(fault);
    let job = run(&s).await;
    let due = s.clock.now_ms() + 60_000;
    let target_stage = if fault == "outro_io" {
        store::ProbeStage::Outro
    } else {
        store::ProbeStage::Intro
    };
    let failed = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
    let stage = failed
        .iter()
        .find(|st| st.key.stage == target_stage)
        .unwrap_or_else(|| panic!("missing failure {job:?} {failed:?}"))
        .clone();
    assert_eq!(
        stage
            .retry_target
            .as_ref()
            .and_then(|t| t.selected_audio_index),
        Some(0),
        "full-window retry target must persist selected_audio_index: {stage:?}"
    );
    reopen_with_late(&mut s, &engine).await;
    engine.requests.lock().unwrap().clear();
    *engine.fault.lock().unwrap() = None;
    (s, engine, stage, due)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_9cc_covered_retry() {
    let samples = [
        ("seed-intro", "intro", 0, 180_000, 0),
        ("seed-outro", "outro", 2_220_000, 2_400_000, 0),
    ];
    let (s, engine, intro, due) = setup_full_window_failure("first_io", &samples).await;
    s.set_time_ms(due - 1_000);
    assert_eq!(s.dispatch_due(), 0, "must not dispatch before due");
    s.set_time_ms(due + 1_000);
    let n = s.dispatch_due();
    wait_ledgers_idle(&s, &intro.key).await;
    s.set_time_ms(due + 610_000);
    let again = s.dispatch_due();
    wait_ledgers_idle(&s, &intro.key).await;
    let reqs = engine.requests.lock().unwrap().clone();
    let stage = s.store.get_probe_stage(&intro.key).unwrap();
    s.manager.shutdown_workers().await.unwrap();
    assert_eq!((n, again), (0, 0), "requests={reqs:?} stage={stage:?}");
    assert!(
        reqs.is_empty(),
        "covered retry must do zero reads: {reqs:?}"
    );
    assert!(
        stage.is_none(),
        "covered retry stage must retire: {stage:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_9cc_covered_retry_controls() {
    // 1. 1ms-off intro sample must NOT retire full-window intro retry.
    {
        let (s, engine, intro, due) =
            setup_full_window_failure("first_io", &[("short", "intro", 0, 179_999, 0)]).await;
        s.set_time_ms(due + 1_000);
        let n = s.dispatch_due();
        wait_ledgers_idle(&s, &intro.key).await;
        let reqs = engine.requests.lock().unwrap().clone();
        s.manager.shutdown_workers().await.unwrap();
        assert_eq!(n, 1, "1ms-off sample must still retry");
        assert!(
            reqs.iter()
                .any(|(_, w)| w.start_ms == 0 && w.end_ms == 180_000)
        );
    }
    // 2. Covered outro retires only outro stage; covered intro with missing outro leaves outro.
    {
        let samples = [
            ("seed-intro", "intro", 0, 180_000, 0),
            ("seed-outro", "outro", 2_220_000, 2_400_000, 0),
        ];
        let (s, engine, outro, due) = setup_full_window_failure("outro_io", &samples).await;
        s.set_time_ms(due + 1_000);
        assert_eq!(s.dispatch_due(), 0);
        let reqs = engine.requests.lock().unwrap().clone();
        let stage = s.store.get_probe_stage(&outro.key).unwrap();
        s.manager.shutdown_workers().await.unwrap();
        assert!(
            reqs.is_empty(),
            "covered outro must do zero reads: {reqs:?}"
        );
        assert!(
            stage.is_none(),
            "covered outro stage must retire: {stage:?}"
        );
    }
    // 3. Track change retires as superseded_context without running old track.
    {
        let (s, engine, intro, due) = setup_full_window_failure("first_io", &[]).await;
        s.manager
            .select_capture_audio(s.ledgers[0].file.path.clone(), 1);
        s.set_time_ms(due + 1_000);
        assert_eq!(s.dispatch_due(), 0);
        assert!(s.store.get_probe_stage(&intro.key).unwrap().is_none());
        assert!(engine.requests.lock().unwrap().is_empty());
        s.manager.shutdown_workers().await.unwrap();
    }
    // 4. Duration growth must NOT retire on the old 2220..2400s outro sample; it captures 2520..2700s.
    {
        let samples = [("seed-outro", "outro", 2_220_000, 2_400_000, 0)];
        let (s, engine, outro, due) = setup_full_window_failure("outro_io", &samples).await;
        let row = &s.ledgers[0];
        let id = row.file.file_id.to_string();
        let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
        s.store
            .put_file_meta_versioned(
                &id,
                &tracks,
                Some(&row.file.version.source_version),
                Some(2_700_000),
            )
            .unwrap();
        s.set_time_ms(due + 1_000);
        assert_eq!(s.dispatch_due(), 1);
        wait_ledgers_idle(&s, &outro.key).await;
        let reqs = engine.requests.lock().unwrap().clone();
        s.manager.shutdown_workers().await.unwrap();
        assert!(
            reqs.iter()
                .any(|(_, w)| w.start_ms == 2_520_000 && w.end_ms == 2_700_000),
            "duration growth must capture new outro window, got {reqs:?}"
        );
    }
}

#[path = "review_1d_outro.rs"]
mod review_1d_outro;
