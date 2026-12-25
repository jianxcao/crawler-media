//! Explicit refresh must keep acknowledged metadata and honor the latest pause.

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use domain::UnitKey;
use serde_json::{Value, json};

use super::super::{insert_file_in_root, post_json, state_with_gated_tracks, wait_job_terminal};
use super::seed_tv_library_and_show;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round30_superseded_metadata_episode_preserves_scan_ack() {
    assert_superseded_metadata_survives(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round30_superseded_metadata_season_preserves_scan_ack() {
    assert_superseded_metadata_survives(true).await;
}

async fn assert_superseded_metadata_survives(season_wide: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let env = state_with_gated_tracks(dir.path(), root.join("Show.S02E01.mkv"));
    let state = &env.state;
    let store = state.store();
    let app = api::router(state.clone());
    let (library, media) = seed_tv_library_and_show(&store, &root, "Round30 TV", false);
    let (blocker, _) = insert_file_in_root(
        &store,
        &root,
        "Show.S02E01.mkv",
        media,
        UnitKey::new(2, 1),
        false,
    );
    let (target, _) = insert_file_in_root(
        &store,
        &root,
        "Show.S01E01.mkv",
        media,
        UnitKey::new(1, 1),
        false,
    );

    state.probe.try_start_workers();
    let row = store.file_coverage_by_id(blocker).unwrap().unwrap();
    state
        .probe
        .request_probe(&row, api::probe_manager::policy::ProbeRequestOrigin::Detail)
        .unwrap();
    env.entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("only metadata worker must be occupied");
    pause(&app).await;

    let file = target.to_string();
    acknowledge_ordinary_scan(&store, media, target, &file);

    let detect_url = format!("/api/v1/libraries/{library}/items/{media}/markers/detect");
    let request = if season_wide {
        json!({"season":1,"mode":"recapture"})
    } else {
        json!({"season":1,"episode":1,"file_id":file,"mode":"recapture"})
    };
    let (status, detect) = post_json(&app, &detect_url, request).await;
    assert_eq!(status, StatusCode::OK, "{detect}");
    let replacement_id = job_id(&detect);
    assert_ne!(replacement_id, "round30-ordinary");
    assert_eq!(
        store
            .get_probe_job("round30-ordinary")
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );
    let explicit = store.active_probe_unit_for_ledger(&file).unwrap().unwrap();
    assert_eq!(
        (explicit.job_id.as_str(), explicit.status.as_str()),
        (replacement_id, "queued")
    );
    assert!(explicit.is_explicit_marker_detection());

    let (status, cancel) = post_json(
        &app,
        "/api/v1/probe/fingerprint/cancel",
        json!({"file_id":file,"include_running":false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancel}");
    assert_eq!(cancel["cancelled_units"], 1, "{cancel}");
    env.release.store(true, Ordering::Release);
    state.probe.shutdown_workers().await.unwrap();
    let db = store.data_dir().to_path_buf();
    drop(app);
    drop(store);
    drop(env);

    let reopened = store::Store::open(&db).unwrap();
    let retained = reopened
        .active_probe_unit_for_ledger(&file)
        .unwrap()
        .expect("cancelling an explicit replacement must not lose already acknowledged metadata");
    assert_eq!(retained.stage, store::ProbeDispatchStage::Metadata);
    assert_ne!(retained.job_id, replacement_id);
    assert!(!retained.is_explicit_marker_detection());
    assert!(retained.has_cancelled_fingerprint_handoff());
    assert!(
        !reopened
            .scan_probe_obligations(20)
            .unwrap()
            .iter()
            .any(|row| row.ledger_id == target)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round30_season_reuse_after_pause_completes_only_requested_library() {
    let dir = tempfile::tempdir().unwrap();
    let root_a = dir.path().join("lib-a");
    let root_b = dir.path().join("lib-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let episode = "Show.S01E01.mkv";
    let path = root_a.join(episode);
    let env = state_with_gated_tracks(dir.path(), path.clone());
    let state = &env.state;
    let store = state.store();
    let app = api::router(state.clone());
    let (lib_a, media) = seed_tv_library_and_show(&store, &root_a, "Round30 Library A", false);
    let lib_b = store
        .create_library(
            domain::MediaKind::Tv,
            "Round30 Library B",
            &[root_b.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap()
        .id;
    insert_file_in_root(&store, &root_a, episode, media, UnitKey::new(1, 1), false);
    let (other, other_path) =
        insert_file_in_root(&store, &root_b, episode, media, UnitKey::new(1, 1), false);

    state.probe.try_start_workers();
    let (url_a, url_b) = (
        format!("/api/v1/libraries/{lib_a}/items/{media}/markers/detect"),
        format!("/api/v1/libraries/{lib_b}/items/{media}/markers/detect"),
    );
    let body = json!({"season":1,"mode":"recapture"});
    let (status, first) = post_json(&app, &url_a, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    env.entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first season must be in metadata");
    let (status, other_job) = post_json(&app, &url_b, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{other_job}");
    assert_ne!(job_id(&first), job_id(&other_job));
    pause_fingerprint(&app).await;

    let (status, retry) = post_json(&app, &url_a, body).await;
    env.release.store(true, Ordering::Release);
    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(retry["already_running"], true, "{retry}");
    assert_eq!(job_id(&retry), job_id(&first));
    assert_eq!(
        wait_job_terminal(&store, job_id(&first)).await.status,
        "succeeded"
    );
    assert!(
        !store
            .list_fingerprint_attempts_for_job(job_id(&first))
            .unwrap()
            .is_empty()
    );
    assert!(env.fp.captured_paths.lock().contains(&path));

    assert!(state.probe.fingerprint_is_paused());
    let other_unit = store
        .active_probe_unit_for_ledger(&other.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(
        (other_unit.job_id.as_str(), other_unit.status.as_str()),
        (job_id(&other_job), "queued")
    );
    assert!(!env.fp.captured_paths.lock().contains(&other_path));
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round30_season_reuse_after_pause_keeps_the_dormant_job_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let env = state_with_gated_tracks(dir.path(), root.join("not-the-episode"));
    let state = &env.state;
    let store = state.store();
    let app = api::router(state.clone());
    let (library, media) = seed_tv_library_and_show(&store, &root, "Queued Round30 TV", false);
    let (file, _) = insert_file_in_root(
        &store,
        &root,
        "Show.S01E01.mkv",
        media,
        UnitKey::new(1, 1),
        false,
    );
    let url = format!("/api/v1/libraries/{library}/items/{media}/markers/detect");
    let body = json!({"season":1,"mode":"recapture"});
    let (status, first) = post_json(&app, &url, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(
        store
            .active_probe_unit_for_ledger(&file.to_string())
            .unwrap()
            .unwrap()
            .status,
        "queued"
    );
    pause_fingerprint(&app).await;

    let (status, retry) = post_json(&app, &url, body).await;
    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(
        job_id(&retry),
        job_id(&first),
        "pending same-season request must reuse the original ID"
    );
    assert_eq!(retry["already_running"], true, "{retry}");
    state.probe.try_start_workers();
    assert_eq!(
        wait_job_terminal(&store, job_id(&first)).await.status,
        "succeeded"
    );
    assert!(state.probe.fingerprint_is_paused());
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round30_season_pause_during_reservation_wins_over_the_old_request() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let env = state_with_gated_tracks(dir.path(), root.join("not-the-episode"));
    let store = env.state.store();
    let app = api::router(env.state.clone());
    let (library, media) = seed_tv_library_and_show(&store, &root, "Pause Race TV", false);
    let (file, _) = insert_file_in_root(
        &store,
        &root,
        "Show.S01E01.mkv",
        media,
        UnitKey::new(1, 1),
        false,
    );

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let store_for_writer = store.clone();
    let writer = std::thread::spawn(move || {
        store_for_writer
            .library_write(|_| {
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok(())
            })
            .unwrap();
    });
    entered_rx.await.unwrap();
    let url = format!("/api/v1/libraries/{library}/items/{media}/markers/detect");
    let work_app = app.clone();
    let request = tokio::spawn(async move {
        post_json(&work_app, &url, json!({"season":1,"mode":"recapture"})).await
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while store.writer_waiters(store::Db::Library) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("season request must reach persistence behind the held writer");
    pause_fingerprint(&app).await;
    release_tx.send(()).unwrap();
    writer.join().unwrap();

    let (status, receipt) = request.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let job = store.get_probe_job(job_id(&receipt)).unwrap().unwrap();
    assert_eq!(job.status, "queued");
    assert_eq!(
        store
            .active_probe_unit_for_ledger(&file.to_string())
            .unwrap()
            .unwrap()
            .job_id,
        job.id
    );
    assert!(env.state.probe.fingerprint_is_paused());
    assert!(
        !env.state.probe.has_paused_exempt_work(),
        "a request waiting on storage restored the exemption revoked by a later pause"
    );
}

fn acknowledge_ordinary_scan(
    store: &api::Store,
    media: domain::MediaId,
    target: domain::LedgerId,
    file: &str,
) {
    let receipt = store
        .scan_probe_obligations(20)
        .unwrap()
        .into_iter()
        .find(|row| row.ledger_id == target)
        .expect("freshly scanned cold file has a metadata obligation");
    assert!(
        store
            .create_probe_job(
                "round30-ordinary",
                "media_probe",
                &media.to_string(),
                Some(1),
                &format!("ledger:{file}"),
                &[store::ProbeJobUnitSpec {
                    ledger_id: file,
                    kind: "tv",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    assert!(
        store
            .ack_scan_probe_obligation_for_work(
                &receipt,
                Some("round30-ordinary"),
                store::ScanProbeFingerprint::NotRequired
            )
            .unwrap()
    );
    assert!(
        !store
            .scan_probe_obligations(20)
            .unwrap()
            .iter()
            .any(|row| row.ledger_id == target)
    );
}

async fn pause(app: &axum::Router) {
    let (status, result) = post_json(app, "/api/v1/probe/pause", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["paused"], true, "{result}");
}

async fn pause_fingerprint(app: &axum::Router) {
    let (status, result) = post_json(app, "/api/v1/probe/fingerprint/pause", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["paused"], true, "{result}");
}

fn job_id(response: &Value) -> &str {
    response["job"]["id"].as_str().expect("marker job id")
}
