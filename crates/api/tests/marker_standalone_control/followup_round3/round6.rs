//! Round 6 standalone control regressions:
//! - Item 3: PATCH /settings/probe/fingerprint updates workers without overwriting paused state.
//! - Item 4: Cross-season `season=NULL` marker jobs resolve per participating season & library.
//! - Item 8: /probe/fingerprint/status separates capture and analysis stage counts.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use domain::{LedgerId, MediaId, UnitKey};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::super::review_round2::{
    create_tv_marker_job, get_markers_json, insert_file_in_root, post_json,
    seed_two_libraries_shared_tv, wait_job_terminal,
};
use super::super::{ControllableFingerprint, common, test_state};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_fingerprint_workers_preserves_paused_and_rejects_invalid_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let (fp, _entered_rx) = ControllableFingerprint::blocking();
    let state = test_state(dir.path(), fp.clone());
    let app = api::router(state.clone());

    let (st_p, paused_status) = post_json(&app, "/api/v1/probe/fingerprint/pause", json!({})).await;
    assert_eq!(st_p, StatusCode::OK);
    assert_eq!(paused_status["paused"], true);

    let patch = |body: Value| {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(common::request(
                    "PATCH",
                    "/api/v1/settings/probe/fingerprint",
                    Some("management-secret"),
                    body,
                ))
                .await
                .unwrap();
            (resp.status(), common::json_body(resp).await)
        }
    };

    for invalid in [
        json!({ "workers": 0 }),
        json!({ "workers": 9 }),
        json!({ "workers": 3, "paused": false }),
        json!({ "workers": 3, "extra": 1 }),
    ] {
        let (st_bad, body_bad) = patch(invalid.clone()).await;
        assert_eq!(st_bad, StatusCode::BAD_REQUEST, "payload={invalid}");
        assert_eq!(
            body_bad["error"]["code"], "probe.invalid",
            "payload={invalid}"
        );
    }

    let (st_ok, body_ok) = patch(json!({ "workers": 3 })).await;
    assert_eq!(
        (
            st_ok,
            body_ok["data"]["workers"].as_u64(),
            body_ok["data"]["paused"].as_bool()
        ),
        (StatusCode::OK, Some(3), Some(true))
    );

    for path in [
        "/api/v1/settings/probe/fingerprint",
        "/api/v1/probe/fingerprint/status",
    ] {
        let (st, body) = get_markers_json(&app, path, "management-secret").await;
        assert_eq!(
            (
                st,
                body["data"]["workers"].as_u64(),
                body["data"]["paused"].as_bool()
            ),
            (StatusCode::OK, Some(3), Some(true))
        );
    }

    let (st_res, _) = post_json(&app, "/api/v1/probe/fingerprint/resume", json!({})).await;
    assert_eq!(st_res, StatusCode::OK);
    let (st_ok2, body_ok2) = patch(json!({ "workers": 4 })).await;
    assert_eq!(
        (
            st_ok2,
            body_ok2["data"]["workers"].as_u64(),
            body_ok2["data"]["paused"].as_bool()
        ),
        (StatusCode::OK, Some(4), Some(false))
    );
}

fn seed_cross_season_libraries(
    store: &api::Store,
    base: &Path,
) -> (
    String,
    String,
    MediaId,
    LedgerId,
    LedgerId,
    std::path::PathBuf,
) {
    let root_a = base.join("tv-xs-a");
    let root_b = base.join("tv-xs-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let lib_a = store
        .create_library(
            domain::MediaKind::Tv,
            "CrossSeason A",
            &[root_a.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id;
    let lib_b = store
        .create_library(
            domain::MediaKind::Tv,
            "CrossSeason B",
            &[root_b.to_str().unwrap()],
            "members",
            true,
            &[],
        )
        .unwrap()
        .id;
    store
        .set_library_intro_settings(&lib_a, true, true)
        .unwrap();
    store
        .set_library_intro_settings(&lib_b, true, true)
        .unwrap();
    let shared = MediaId::new();
    store
        .insert_media(&domain::Media {
            id: shared,
            kind: domain::MediaKind::Tv,
            title: "Cross Season Show".into(),
            year: Some(2025),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let (fid_a1, _) = insert_file_in_root(
        store,
        &root_a,
        "Show.S01E01.A.mkv",
        shared,
        UnitKey::new(1, 1),
        true,
    );
    let (fid_a2, _) = insert_file_in_root(
        store,
        &root_a,
        "Show.S02E01.A.mkv",
        shared,
        UnitKey::new(2, 1),
        true,
    );
    (lib_a, lib_b, shared, fid_a1, fid_a2, root_b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_season_item_probe_marker_refresh_is_visible_in_each_participating_season() {
    let dir = tempfile::tempdir().unwrap();
    let (fp, entered_rx) = ControllableFingerprint::blocking();
    let state = test_state(dir.path(), fp.clone());
    let app = api::router(state.clone());
    let (lib_a, lib_b, shared, fid_a1, fid_a2, root_b) =
        seed_cross_season_libraries(&state.store(), dir.path());

    // Older terminal season-1 job confirms active cross-season job takes priority.
    create_tv_marker_job(
        &state.store(),
        "old-s1-terminal",
        "fingerprint_probe",
        shared,
        &format!("old:{fid_a1}"),
        &[fid_a1],
    );
    state
        .store()
        .finish_probe_unit("old-s1-terminal", &fid_a1.to_string(), true, None)
        .unwrap();

    state.probe.try_start_workers();
    let refresh_units: Vec<_> = [fid_a1, fid_a2]
        .into_iter()
        .map(|fid| api::probe_manager::ProbeUnit {
            row: state.store().file_coverage_by_id(fid).unwrap().unwrap(),
            kind: domain::MediaKind::Tv,
            force_fingerprint: true,
            reuse_fingerprint_cache: false,
            overwrite_markers: true,
            reuse_media_info_cache: false,
            marker_refresh_id: None,
            job_id: None,
        })
        .collect();
    assert_eq!(
        state
            .probe
            .enqueue_forced_item_refresh_for_test(refresh_units)
            .unwrap(),
        2
    );

    // Seed Library B file after enqueuing J as cross-library control.
    insert_file_in_root(
        &state.store(),
        &root_b,
        "Show.S01E01.B.mkv",
        shared,
        UnitKey::new(1, 1),
        true,
    );
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("cross-season item probe must enter capture");

    let job_id = state
        .store()
        .active_probe_unit_for_ledger(&fid_a1.to_string())
        .unwrap()
        .or_else(|| {
            state
                .store()
                .active_probe_unit_for_ledger(&fid_a2.to_string())
                .unwrap()
        })
        .expect("active unit from item probe")
        .job_id;
    assert!(
        state
            .store()
            .get_probe_job(&job_id)
            .unwrap()
            .unwrap()
            .season
            .is_none()
    );

    for season in [1u32, 2u32] {
        let url = format!("/api/v1/libraries/{lib_a}/items/{shared}/markers?season={season}");
        let (st, body) = get_markers_json(&app, &url, "management-secret").await;
        assert_eq!(
            (
                st,
                body["data"]["active"].as_bool(),
                body["data"]["job"]["id"].as_str()
            ),
            (StatusCode::OK, Some(true), Some(job_id.as_str())),
            "season={season} {body}"
        );
        assert_eq!(body["data"]["episodes"][0]["detection"]["job_id"], job_id);
    }
    for url in [
        format!("/api/v1/libraries/{lib_a}/items/{shared}/markers?season=3"),
        format!("/api/v1/libraries/{lib_b}/items/{shared}/markers?season=1"),
    ] {
        let (_, body) = get_markers_json(&app, &url, "management-secret").await;
        assert_eq!(body["data"]["active"], false, "{url} {body}");
        assert!(body["data"]["job"].is_null(), "{url} {body}");
    }

    fp.block_capture.store(false, Ordering::Release);
    assert_eq!(
        wait_job_terminal(&state.store(), &job_id).await.status,
        "succeeded"
    );
    for season in [1u32, 2u32] {
        let url = format!("/api/v1/libraries/{lib_a}/items/{shared}/markers?season={season}");
        let (_, body) = get_markers_json(&app, &url, "management-secret").await;
        assert_eq!(
            (
                body["data"]["active"].as_bool(),
                body["data"]["job"]["id"].as_str(),
                body["data"]["job"]["status"].as_str()
            ),
            (Some(false), Some(job_id.as_str()), Some("succeeded"))
        );
    }
    state.probe.shutdown_workers().await.unwrap();
}

fn handoff_file_to_analysis_queue(
    store: &api::Store,
    shared: MediaId,
    job_id: &str,
    fid: LedgerId,
) {
    create_tv_marker_job(
        store,
        job_id,
        "fingerprint_probe",
        shared,
        &format!("ledger:{fid}"),
        &[fid],
    );
    assert!(
        store
            .start_probe_unit(
                job_id,
                &fid.to_string(),
                store::ProbeDispatchStage::Fingerprint
            )
            .unwrap()
    );
    let target = store.file_coverage_by_id(fid).unwrap().unwrap();
    store
        .put_fingerprint_cache(
            &fid.to_string(),
            &store::FingerprintCacheEntry {
                cache_key: "ctx-an".into(),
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
    let participant = store
        .prepare_probe_analysis(&store::ProbeAnalysisRequest {
            dispatch: store::ProbeDispatchId {
                job_id: job_id.into(),
                ledger_id: fid.to_string(),
                stage: store::ProbeDispatchStage::Fingerprint,
            },
            target,
            season: 1,
            sampling_mode: "full_window".into(),
            analysis_policy_key: "default".into(),
            analysis_policy_json: "{}".into(),
            capture_context_key: "ctx-an".into(),
            required_kinds: vec![],
            selected_audio_index: None,
        })
        .unwrap();
    assert!(store.advance_probe_unit_to_analysis(&participant).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fingerprint_status_separates_capture_and_analysis_stage_counts() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (_lib_a, _lib_b, shared, fid_a, fid_b) =
        seed_two_libraries_shared_tv(&state.store(), dir.path(), true);

    let counts = |app: axum::Router| async move {
        let (_, st) = get_markers_json(
            &app,
            "/api/v1/probe/fingerprint/status",
            "management-secret",
        )
        .await;
        (
            st["data"]["queued_fingerprint"].as_u64(),
            st["data"]["running_fingerprint"].as_u64(),
            st["data"]["queued_analysis"].as_u64(),
            st["data"]["running_analysis"].as_u64(),
        )
    };

    handoff_file_to_analysis_queue(&state.store(), shared, "job-an", fid_a);
    assert_eq!(
        counts(app.clone()).await,
        (Some(0), Some(0), Some(1), Some(0))
    );

    create_tv_marker_job(
        &state.store(),
        "job-fp",
        "fingerprint_probe",
        shared,
        &format!("ledger:{fid_b}"),
        &[fid_b],
    );
    assert_eq!(
        counts(app.clone()).await,
        (Some(1), Some(0), Some(1), Some(0))
    );

    let loaded = state
        .store()
        .probe_analysis_participants(shared, 1, None, 16)
        .unwrap();
    assert!(
        state
            .store()
            .claim_probe_analysis("tok-1", &loaded)
            .unwrap()
            .is_some()
    );
    assert_eq!(counts(app).await, (Some(1), Some(0), Some(0), Some(1)));
}
