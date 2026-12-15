//! Round 14 diagnostics TDD regressions:
//! - Item 3: per-file detection ordering is independent of when sibling episodes finish in parent jobs.
//! - Item 4: queued analysis unit must not mask a running fingerprint capture as `analyzing`.
//! - Item 6: job `queue_wait_ms` is computed from persisted `started_at_ms - created_at_ms`.

use axum::http::StatusCode;
use domain::{Confidence, LedgerId, QualitySource, UnitKey};
use serde_json::{Value, json};
use store::{ProbeDispatchStage, ProbeJobUnitSpec, ScannedLedger};
use tower::ServiceExt;

use super::{ControllableFingerprint, common, seed_tv_library_and_episodes, test_state};

async fn get_markers_data(app: &axum::Router, url: &str) -> Value {
    let resp = app
        .clone()
        .oneshot(common::request(
            "GET",
            url,
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    common::json_data(resp).await
}

fn find_row_by_file(diag: &Value, file_id: LedgerId) -> &Value {
    let target = file_id.to_string();
    diag["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["file_id"].as_str() == Some(target.as_str()))
        .expect("file row must exist")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_file_diagnostics_order_is_independent_of_sibling_finish_time() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());

    let (lib_id, media_id, ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);
    let (ep1, ep2) = (ep_ids[0], ep_ids[1]);
    let (ep1_s, ep2_s) = (ep1.to_string(), ep2.to_string());
    let media_s = media_id.to_string();
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

    // Seed a second file for E01 to verify multi-file same-episode isolation too.
    let ep1_row = state.store().file_coverage_by_id(ep1).unwrap().unwrap();
    let ep1_alt_path = ep1_row.file.path.with_file_name("Severance.S01E01.alt.mkv");
    std::fs::write(&ep1_alt_path, b"alt1").unwrap();
    let ep1_alt = LedgerId::new();
    let alt_sv = api::fingerprint_job::current_source_version(&ep1_alt_path);
    state
        .store()
        .insert_scanned_files(
            &[ScannedLedger {
                file_id: ep1_alt,
                media_id,
                path: ep1_alt_path.to_string_lossy().into_owned(),
                units: vec![UnitKey::new(1, 1)],
                resolution: Some("2160p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: alt_sv,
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
    let ep1_alt_s = ep1_alt.to_string();

    // 1. Batch job A covers E01, E01-alt, and E02.
    let job_a = format!("job-a-{}", uuid::Uuid::new_v4());
    assert!(
        state
            .store()
            .create_probe_job(
                &job_a,
                "marker_refresh",
                &media_s,
                Some(1),
                &format!("scope:{job_a}"),
                &[
                    ProbeJobUnitSpec {
                        ledger_id: &ep1_s,
                        kind: "fingerprint",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                    ProbeJobUnitSpec {
                        ledger_id: &ep1_alt_s,
                        kind: "fingerprint",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                    ProbeJobUnitSpec {
                        ledger_id: &ep2_s,
                        kind: "fingerprint",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                ],
            )
            .unwrap()
    );
    // E01 fails early in A; E01-alt succeeds in A; E02 keeps running in A.
    state
        .store()
        .finish_probe_unit(&job_a, &ep1_s, false, Some("batch-a-e1-failed"))
        .unwrap();
    state
        .store()
        .finish_probe_unit(&job_a, &ep1_alt_s, true, None)
        .unwrap();
    state
        .store()
        .start_probe_unit(&job_a, &ep2_s, ProbeDispatchStage::Metadata)
        .unwrap();

    // 2. Retry job B runs for E01 alone and finishes BEFORE job A finishes.
    let job_b = format!("job-b-{}", uuid::Uuid::new_v4());
    assert!(
        state
            .store()
            .create_probe_job(
                &job_b,
                "media_probe",
                &media_s,
                Some(1),
                &format!("scope:{job_b}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &ep1_s,
                    kind: "media_probe",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: false,
                }],
            )
            .unwrap()
    );
    state
        .store()
        .finish_probe_unit_with_status(&job_b, &ep1_s, "failed", None, Some("retry-b-e1-failed"))
        .unwrap();
    state
        .store()
        .finish_probe_job(&job_b, false, Some("retry-b-e1-failed"))
        .unwrap();

    // Before A finishes: E01 -> B, E01-alt -> A, E02 -> A (running).
    let diag_before = get_markers_data(&app, &url).await;
    assert_eq!(
        find_row_by_file(&diag_before, ep1)["detection"]["job_id"],
        job_b
    );
    assert_eq!(
        find_row_by_file(&diag_before, ep1)["detection"]["error"],
        "retry-b-e1-failed"
    );
    assert_eq!(
        find_row_by_file(&diag_before, ep1_alt)["detection"]["job_id"],
        job_a
    );
    assert_eq!(
        find_row_by_file(&diag_before, ep2)["detection"]["job_id"],
        job_a
    );

    // 3. Sleep briefly so job A's finished_at_ms is strictly LATER than job B's, then finish E02 in A.
    std::thread::sleep(std::time::Duration::from_millis(15));
    let ep2_ver = state
        .store()
        .file_coverage_by_id(ep2)
        .unwrap()
        .unwrap()
        .file
        .version;
    let ep2_outcome = json!({
        "status": "verified",
        "source_revision": ep2_ver.revision,
        "source_version": ep2_ver.source_version,
        "kinds": {
            "intro": { "status": "verified", "decision": "verified", "reason": Value::Null },
            "outro": { "status": "no_match", "decision": "no_match", "reason": Value::Null }
        }
    })
    .to_string();
    state
        .store()
        .put_probe_detection_outcome(&job_a, &ep2_s, &ep2_outcome)
        .unwrap();
    state
        .store()
        .finish_probe_unit(&job_a, &ep2_s, true, None)
        .unwrap();
    state
        .store()
        .finish_probe_job(&job_a, false, Some("batch-a-e1-failed"))
        .unwrap();

    // After A finishes: E01 MUST STILL report retry B (not regress to A!), E01-alt & E02 report A!
    let diag_after = get_markers_data(&app, &url).await;
    let row_e1 = find_row_by_file(&diag_after, ep1);
    assert_eq!(
        row_e1["detection"]["job_id"], job_b,
        "E01 must keep retry B after sibling E02 finishes A later: {diag_after}"
    );
    assert_eq!(row_e1["detection"]["error"], "retry-b-e1-failed");
    assert_eq!(
        find_row_by_file(&diag_after, ep1_alt)["detection"]["job_id"],
        job_a
    );
    assert_eq!(
        find_row_by_file(&diag_after, ep2)["detection"]["job_id"],
        job_a
    );
    assert_eq!(
        find_row_by_file(&diag_after, ep2)["detection"]["intro"]["decision"],
        "verified"
    );

    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_analysis_unit_does_not_mask_running_capture_as_analyzing() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());

    let (lib_id, media_id, ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);
    let (ep1, ep2) = (ep_ids[0], ep_ids[1]);
    let (ep1_s, ep2_s) = (ep1.to_string(), ep2.to_string());
    let media_s = media_id.to_string();
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

    let job_id = format!("job-phase-{}", uuid::Uuid::new_v4());
    assert!(
        state
            .store()
            .create_probe_job(
                &job_id,
                "marker_refresh",
                &media_s,
                Some(1),
                &format!("scope:{job_id}"),
                &[
                    ProbeJobUnitSpec {
                        ledger_id: &ep1_s,
                        kind: "fingerprint",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                    ProbeJobUnitSpec {
                        ledger_id: &ep2_s,
                        kind: "fingerprint",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: false,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    },
                ],
            )
            .unwrap()
    );

    // 1. Only queued units -> `queued`.
    assert_eq!(get_markers_data(&app, &url).await["job"]["phase"], "queued");

    // 2. E01 running metadata -> `probing_metadata`.
    assert!(
        state
            .store()
            .start_probe_unit(&job_id, &ep1_s, ProbeDispatchStage::Metadata)
            .unwrap()
    );
    assert_eq!(
        get_markers_data(&app, &url).await["job"]["phase"],
        "probing_metadata"
    );

    // 3. E01 advances to `analysis/queued`, E02 runs `fingerprint/running` -> MUST be `capturing`!
    assert!(
        state
            .store()
            .advance_probe_unit_to_fingerprint(&job_id, &ep1_s)
            .unwrap()
    );
    assert!(
        state
            .store()
            .start_probe_unit(&job_id, &ep1_s, ProbeDispatchStage::Fingerprint)
            .unwrap()
    );
    let ep1_cov = state.store().file_coverage_by_id(ep1).unwrap().unwrap();
    state
        .store()
        .put_fingerprint_cache(
            &ep1_s,
            &store::FingerprintCacheEntry {
                cache_key: "ctx-phase".into(),
                algorithm_version: 1,
                sample_duration_secs: 180,
                media_duration_ms: Some(1_500_000),
                intro: marker::CapturedFingerprint {
                    window: marker::SampleWindow::new(0, 180_000),
                    words: vec![1, 2, 3],
                    pcm_duration_ms: Some(180_000),
                    metrics: Default::default(),
                },
                outro: None,
            },
        )
        .unwrap();
    let participant = state
        .store()
        .prepare_probe_analysis(&store::ProbeAnalysisRequest {
            dispatch: store::ProbeDispatchId {
                job_id: job_id.clone(),
                ledger_id: ep1_s.clone(),
                stage: ProbeDispatchStage::Fingerprint,
            },
            target: ep1_cov,
            season: 1,
            sampling_mode: "full_window".into(),
            analysis_policy_key: "p1".into(),
            analysis_policy_json: "{}".into(),
            capture_context_key: "ctx-phase".into(),
            required_kinds: vec![],
        })
        .unwrap();
    assert!(
        state
            .store()
            .advance_probe_unit_to_analysis(&participant)
            .unwrap()
    );
    assert!(
        state
            .store()
            .advance_probe_unit_to_fingerprint(&job_id, &ep2_s)
            .unwrap()
    );
    assert!(
        state
            .store()
            .start_probe_unit(&job_id, &ep2_s, ProbeDispatchStage::Fingerprint)
            .unwrap()
    );
    let diag_mixed = get_markers_data(&app, &url).await;
    assert_eq!(
        diag_mixed["job"]["phase"], "capturing",
        "queued analysis unit must NOT mask running fingerprint capture: {diag_mixed}"
    );

    // 4. Claim E01 analysis (`analysis/running`) -> `analyzing`.
    let claim = state
        .store()
        .claim_probe_analysis("claim-phase-1", &[participant])
        .unwrap()
        .expect("analysis claim should succeed");
    assert_eq!(
        get_markers_data(&app, &url).await["job"]["phase"],
        "analyzing"
    );
    drop(claim);

    // 5. E01 finishes analysis (`analysis/succeeded`) while E02 is still capturing -> `capturing`.
    state
        .store()
        .finish_probe_unit(&job_id, &ep1_s, true, None)
        .unwrap();
    let diag_post_e1 = get_markers_data(&app, &url).await;
    assert_eq!(
        diag_post_e1["job"]["phase"], "capturing",
        "terminal analysis unit must NOT mask running fingerprint capture: {diag_post_e1}"
    );

    // 6. E02 finishes -> job terminal (`succeeded`).
    state
        .store()
        .finish_probe_unit(&job_id, &ep2_s, true, None)
        .unwrap();
    state.store().finish_probe_job(&job_id, true, None).unwrap();
    assert_eq!(
        get_markers_data(&app, &url).await["job"]["phase"],
        "succeeded"
    );

    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_queue_wait_ms_computed_from_persisted_timestamps_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());

    let (lib_id, media_id, ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1], false);
    let ep1_s = ep_ids[0].to_string();
    let media_s = media_id.to_string();
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

    // 1. Queued job (not yet started): queue_wait_ms must be null.
    let job_id = format!("job-qwait-{}", uuid::Uuid::new_v4());
    assert!(
        state
            .store()
            .create_probe_job(
                &job_id,
                "marker_refresh",
                &media_s,
                Some(1),
                &format!("scope:{job_id}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &ep1_s,
                    kind: "fingerprint",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    let diag_queued = get_markers_data(&app, &url).await;
    assert!(
        diag_queued["job"]["queue_wait_ms"].is_null(),
        "unstarted job must report null queue_wait_ms: {diag_queued}"
    );
    assert!(diag_queued["job"]["priority_wait_ms"].is_null());

    // 2. Zero queue wait (`started_at_ms == created_at_ms`): queue_wait_ms == 0.
    assert!(
        state
            .store()
            .start_probe_unit(&job_id, &ep1_s, ProbeDispatchStage::Metadata)
            .unwrap()
    );
    state
        .store()
        .with_writer(store::Db::Library, |conn| {
            conn.execute(
                "UPDATE probe_jobs SET started_at_ms = created_at_ms WHERE id = ?1",
                [&job_id],
            )?;
            Ok(())
        })
        .unwrap();
    let diag_zero = get_markers_data(&app, &url).await;
    assert_eq!(
        diag_zero["job"]["queue_wait_ms"], 0,
        "started_at_ms == created_at_ms must report 0: {diag_zero}"
    );

    // 3. Positive queue wait (`started_at_ms = created_at_ms + 125`): queue_wait_ms == 125.
    state
        .store()
        .with_writer(store::Db::Library, |conn| {
            conn.execute(
                "UPDATE probe_jobs SET started_at_ms = created_at_ms + 125 WHERE id = ?1",
                [&job_id],
            )?;
            Ok(())
        })
        .unwrap();
    let diag_pos = get_markers_data(&app, &url).await;
    assert_eq!(
        diag_pos["job"]["queue_wait_ms"], 125,
        "started_at_ms = created_at_ms + 125 must report 125: {diag_pos}"
    );
    assert!(diag_pos["job"]["priority_wait_ms"].is_null());

    // 4. Terminal job survives Store reopen with identical queue_wait_ms == 125.
    state
        .store()
        .finish_probe_unit(&job_id, &ep1_s, true, None)
        .unwrap();
    state.store().finish_probe_job(&job_id, true, None).unwrap();
    state.probe.shutdown_workers().await.unwrap();
    drop(app);
    drop(state);

    let reopened = test_state(dir.path(), ControllableFingerprint::fast());
    let reopened_app = api::router(reopened.clone());
    let diag_reopened = get_markers_data(&reopened_app, &url).await;
    assert_eq!(diag_reopened["job"]["id"], job_id);
    assert_eq!(diag_reopened["job"]["status"], "succeeded");
    assert_eq!(
        diag_reopened["job"]["queue_wait_ms"], 125,
        "reopened Store must preserve persisted queue_wait_ms: {diag_reopened}"
    );
    assert!(diag_reopened["job"]["priority_wait_ms"].is_null());
    reopened.probe.shutdown_workers().await.unwrap();
}
