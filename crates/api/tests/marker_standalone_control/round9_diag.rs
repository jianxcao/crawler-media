use super::*;

#[allow(clippy::too_many_arguments)]
fn seed_finished_job(
    store: &api::Store,
    id: &str,
    kind: &str,
    media_id: MediaId,
    ledger_id: &str,
    force_fp: bool,
    overwrite: bool,
    status: &str,
) {
    store
        .create_probe_job(
            id,
            kind,
            &media_id.to_string(),
            Some(1),
            &format!("scope:{id}"),
            &[store::ProbeJobUnitSpec {
                ledger_id,
                kind,
                force_fingerprint: force_fp,
                reuse_fingerprint_cache: !overwrite,
                overwrite_markers: overwrite,
                reuse_media_info_cache: false,
            }],
        )
        .unwrap();
    store
        .finish_probe_unit_with_status(
            id,
            ledger_id,
            status,
            None,
            (status == "failed").then_some("older failure"),
        )
        .unwrap();
}

#[tokio::test]
async fn season_diagnostics_retains_succeeded_and_partial_explicit_single_episode_media_probe_jobs()
{
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib1_id, media_id, ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);

    // Seed a second library containing a file for the same media_id/season.
    let lib2_root = dir.path().join("tv-other");
    std::fs::create_dir_all(&lib2_root).unwrap();
    let lib2 = state
        .store()
        .create_library(
            MediaKind::Tv,
            "TV-Other",
            &[lib2_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let p_other = lib2_root.join("Severance.S01E01.mkv");
    std::fs::write(&p_other, b"other").unwrap();
    let lib2_file = LedgerId::new();
    state
        .store()
        .insert_scanned_files(
            &[ScannedLedger {
                file_id: lib2_file,
                media_id,
                path: p_other.to_string_lossy().into_owned(),
                units: vec![UnitKey::new(1, 1)],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: api::fingerprint_job::current_source_version(&p_other),
                source_digest: None,
                size_bytes: None,
                created_ns: None,
                modified_ns: None,
                artwork: Default::default(),
                observations: Vec::new(),
            }],
            99,
        )
        .unwrap();
    assert_ne!(lib2.id, lib1_id);

    // Seed an earlier failed marker_refresh job so fallback-to-old-failure is caught.
    let ep0 = ep_ids[0].to_string();
    let ep1 = ep_ids[1].to_string();
    seed_finished_job(
        &state.store(),
        "job-old-failed-r9",
        "marker_refresh",
        media_id,
        &ep0,
        true,
        true,
        "failed",
    );

    // Trigger explicit single-episode detection on uncached ep0 -> creates media_probe job.
    let resp = app
        .clone()
        .oneshot(common::request(
            "POST",
            &format!("/api/v1/libraries/{lib1_id}/items/{media_id}/markers/detect"),
            Some("management-secret"),
            json!({ "season": 1, "episode": 1, "mode": "recapture" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let queued = common::json_data(resp).await;
    let explicit_job_id = queued["job"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        state
            .store()
            .get_probe_job(&explicit_job_id)
            .unwrap()
            .unwrap()
            .kind,
        "media_probe"
    );

    // Drive the explicit single-episode media_probe job to terminal succeeded.
    state
        .store()
        .finish_probe_unit_with_status(&explicit_job_id, &ep0, "succeeded", None, None)
        .unwrap();

    let get_diag = || async {
        let r = app
            .clone()
            .oneshot(common::request(
                "GET",
                &format!("/api/v1/libraries/{lib1_id}/items/{media_id}/markers?season=1"),
                Some("management-secret"),
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        common::json_data(r).await
    };

    let diag = get_diag().await;
    assert_eq!(
        diag["job"]["id"].as_str(),
        Some(explicit_job_id.as_str()),
        "succeeded explicit media_probe must not fall back to older failed job: {diag}"
    );
    assert_eq!(diag["job"]["status"].as_str(), Some("succeeded"));

    // Ordinary background media_probe & another library's explicit job must NOT override lib1's job.
    seed_finished_job(
        &state.store(),
        "job-bg-meta-r9",
        "media_probe",
        media_id,
        &ep1,
        false,
        false,
        "succeeded",
    );
    seed_finished_job(
        &state.store(),
        "job-other-lib-r9",
        "media_probe",
        media_id,
        &lib2_file.to_string(),
        true,
        true,
        "succeeded",
    );
    let diag_after_noise = get_diag().await;
    assert_eq!(
        diag_after_noise["job"]["id"].as_str(),
        Some(explicit_job_id.as_str()),
        "background media_probe or other-library explicit job must not override lib1: {diag_after_noise}"
    );

    // A partial explicit media_probe job in lib1 must also be surfaced as latest marker job.
    seed_finished_job(
        &state.store(),
        "job-explicit-partial-r9",
        "media_probe",
        media_id,
        &ep0,
        true,
        true,
        "partial",
    );
    let diag_partial = get_diag().await;
    assert_eq!(
        diag_partial["job"]["id"].as_str(),
        Some("job-explicit-partial-r9"),
        "partial explicit media_probe must be surfaced: {diag_partial}"
    );
    assert_eq!(diag_partial["job"]["status"].as_str(), Some("partial"));
}
