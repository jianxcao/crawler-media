//! Round 12 Item 8: current item diagnostics must select fingerprint detection outcomes
//! matching the current Library `(source_revision, source_version)` on both TV and Movie items.

use std::path::Path;

use axum::http::StatusCode;
use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource, UnitKey};
use serde_json::{Value, json};
use store::{ProbeJobUnitSpec, ScannedLedger};
use tower::ServiceExt;

use super::{ControllableFingerprint, common, test_state};

#[path = "round12_version_diagnostics/round29.rs"]
mod round29;

fn seed_item(
    store: &api::Store,
    root: &Path,
    kind: MediaKind,
    title: &str,
    filename: &str,
    unit: UnitKey,
) -> (String, MediaId, LedgerId, std::path::PathBuf) {
    let dir_name = if kind == MediaKind::Tv {
        "tv_v8"
    } else {
        "mv_v8"
    };
    let lib_root = root.join(dir_name);
    std::fs::create_dir_all(&lib_root).unwrap();
    let lib = store
        .create_library(
            kind,
            title,
            &[lib_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind,
            title: title.into(),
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
    let path = lib_root.join(filename);
    std::fs::write(&path, b"https://fixture.invalid/v1.mkv\n").unwrap();
    let fid = LedgerId::new();
    let sv = api::fingerprint_job::current_source_version(&path);
    store
        .insert_scanned_files(
            &[ScannedLedger {
                file_id: fid,
                media_id,
                path: path.to_string_lossy().into_owned(),
                units: vec![unit],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: sv,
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
    (lib.id, media_id, fid, path)
}

fn record_terminal_outcome(
    store: &api::Store,
    media_id: MediaId,
    season: Option<u32>,
    fid: LedgerId,
    ver: &domain::FileVersion,
    decision: &str,
) -> String {
    let job_id = format!("job-{}", uuid::Uuid::new_v4());
    let fid_s = fid.to_string();
    let media_s = media_id.to_string();
    let created = store
        .create_probe_job(
            &job_id,
            "marker_refresh",
            &media_s,
            season,
            &format!("scope:{job_id}"),
            &[ProbeJobUnitSpec {
                ledger_id: &fid_s,
                kind: "fingerprint",
                force_fingerprint: true,
                reuse_fingerprint_cache: true,
                overwrite_markers: true,
                reuse_media_info_cache: true,
            }],
        )
        .unwrap();
    assert!(created);
    let outcome = json!({
        "status": decision,
        "source_revision": ver.revision,
        "source_version": ver.source_version,
        "kinds": {
            "intro": { "status": decision, "decision": decision, "reason": Value::Null },
            "outro": { "status": decision, "decision": decision, "reason": Value::Null }
        }
    })
    .to_string();
    store
        .put_probe_detection_outcome(&job_id, &fid_s, &outcome)
        .unwrap();
    store
        .finish_probe_unit(&job_id, &fid_s, true, None)
        .unwrap();
    job_id
}

fn replace_file(
    store: &api::Store,
    lib_id: &str,
    fid: LedgerId,
    path: &Path,
    new_bytes: &[u8],
) -> domain::FileVersion {
    std::fs::write(path, new_bytes).unwrap();
    let prev = store
        .file_coverage_by_id(fid)
        .unwrap()
        .unwrap()
        .file
        .version;
    let new_sv = api::fingerprint_job::current_source_version(path);
    let scope = store::library_write::WriteScope {
        library_id: lib_id.parse().unwrap(),
        config_revision: 0,
    };
    store
        .replace_file_source(
            &scope,
            fid,
            &prev,
            &library::SourceObservation {
                source_version: new_sv,
                content_digest: None,
                size_bytes: Some(new_bytes.len() as u64),
                created_ns: None,
                modified_ns: None,
            },
            1_700_000_000_000,
        )
        .unwrap()
}

async fn get_markers(app: &axum::Router, url: &str) -> Value {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_filter_fingerprint_decision_by_current_source_version_for_tv_and_movie() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());

    // --- TV flow: test both `no_match` and `verified` across source replacement ---
    let (lib_id, media_id, fid, path) = seed_item(
        &state.store(),
        dir.path(),
        MediaKind::Tv,
        "DiagVerTv",
        "DiagVerTv.S01E01.strm",
        UnitKey::new(1, 1),
    );
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

    // 1. Version A: terminal `no_match` -> visible on version A.
    let ver_a = state
        .store()
        .file_coverage_by_id(fid)
        .unwrap()
        .unwrap()
        .file
        .version;
    let job_a = record_terminal_outcome(&state.store(), media_id, Some(1), fid, &ver_a, "no_match");
    let diag_a = get_markers(&app, &url).await;
    assert_eq!(diag_a["episodes"][0]["detection"]["job_id"], job_a);
    assert_eq!(
        diag_a["episodes"][0]["detection"]["intro"]["decision"],
        "no_match"
    );

    // 2. Replace with Version B -> MUST NOT show Version A's `no_match` badge!
    let ver_b = replace_file(
        &state.store(),
        &lib_id,
        fid,
        &path,
        b"https://fixture.invalid/v2.mkv\n",
    );
    let diag_b_empty = get_markers(&app, &url).await;
    assert!(
        diag_b_empty["episodes"][0]["detection"]["intro"].is_null(),
        "version B must NOT inherit version A's no_match decision: {diag_b_empty}"
    );
    assert!(
        diag_b_empty["episodes"][0]["detection"].is_null(),
        "version B with no new units must have null detection: {diag_b_empty}"
    );

    // 3. Historical job query still sees Version A's old result!
    let hist_units = state.store().probe_job_units(&job_a).unwrap();
    assert_eq!(hist_units.len(), 1);
    assert!(
        hist_units[0]
            .detection_outcome_json
            .as_deref()
            .unwrap()
            .contains("no_match")
    );

    // 4. Version B starts detecting (active queued job) -> returns NEW active job!
    let active_b_id = format!("job-{}", uuid::Uuid::new_v4());
    let fid_s = fid.to_string();
    let media_s = media_id.to_string();
    assert!(
        state
            .store()
            .create_probe_job(
                &active_b_id,
                "marker_refresh",
                &media_s,
                Some(1),
                &format!("scope:{active_b_id}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &fid_s,
                    kind: "fingerprint",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    let diag_b_running = get_markers(&app, &url).await;
    assert_eq!(
        diag_b_running["episodes"][0]["detection"]["job_id"], active_b_id,
        "active detection for version B must be surfaced instead of old version A: {diag_b_running}"
    );
    assert!(diag_b_running["episodes"][0]["detection"]["intro"].is_null());

    // 5. Version B's active job completes with `verified` -> visible on Version B.
    let ver_b_outcome = json!({
        "status": "verified",
        "source_revision": ver_b.revision,
        "source_version": ver_b.source_version,
        "kinds": {
            "intro": { "status": "verified", "decision": "verified", "reason": Value::Null },
            "outro": { "status": "verified", "decision": "verified", "reason": Value::Null }
        }
    })
    .to_string();
    state
        .store()
        .put_probe_detection_outcome(&active_b_id, &fid_s, &ver_b_outcome)
        .unwrap();
    state
        .store()
        .finish_probe_unit(&active_b_id, &fid_s, true, None)
        .unwrap();
    let diag_b_done = get_markers(&app, &url).await;
    assert_eq!(
        diag_b_done["episodes"][0]["detection"]["job_id"],
        active_b_id
    );
    assert_eq!(
        diag_b_done["episodes"][0]["detection"]["intro"]["decision"],
        "verified"
    );

    // 6. Replace with Version C -> MUST NOT show Version B's `verified` badge!
    let _ver_c = replace_file(
        &state.store(),
        &lib_id,
        fid,
        &path,
        b"https://fixture.invalid/v3.mkv\n",
    );
    let diag_c = get_markers(&app, &url).await;
    assert!(
        diag_c["episodes"][0]["detection"]["intro"].is_null(),
        "version C must NOT inherit version B's verified decision: {diag_c}"
    );

    // --- Movie flow (goes through build_file_entry as well) ---
    let (mv_lib, mv_id, mv_fid, mv_path) = seed_item(
        &state.store(),
        dir.path(),
        MediaKind::Movie,
        "DiagVerMovie",
        "DiagVerMovie.2025.strm",
        UnitKey::WHOLE,
    );
    let mv_url = format!("/api/v1/libraries/{mv_lib}/items/{mv_id}/markers");
    let mv_v1 = state
        .store()
        .file_coverage_by_id(mv_fid)
        .unwrap()
        .unwrap()
        .file
        .version;
    let _mv_job1 = record_terminal_outcome(&state.store(), mv_id, None, mv_fid, &mv_v1, "verified");
    assert_eq!(
        get_markers(&app, &mv_url).await["episodes"][0]["detection"]["intro"]["decision"],
        "verified"
    );
    let _mv_v2 = replace_file(
        &state.store(),
        &mv_lib,
        mv_fid,
        &mv_path,
        b"https://fixture.invalid/mv-v2.mkv\n",
    );
    let mv_diag_v2 = get_markers(&app, &mv_url).await;
    assert!(
        mv_diag_v2["episodes"][0]["detection"]["intro"].is_null(),
        "replaced movie must NOT inherit previous version's verified decision: {mv_diag_v2}"
    );

    state.probe.shutdown_workers().await.unwrap();
}

fn create_and_finish_explicit_metadata_attempt(
    store: &api::Store,
    media_id: MediaId,
    fid: LedgerId,
    unit_status: &str,
    error: Option<&str>,
) -> String {
    let job_id = format!("job-{}", uuid::Uuid::new_v4());
    let fid_s = fid.to_string();
    let media_s = media_id.to_string();
    assert!(
        store
            .create_probe_job(
                &job_id,
                "media_probe",
                &media_s,
                Some(1),
                &format!("scope:{job_id}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &fid_s,
                    kind: "media_probe",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: false,
                }],
            )
            .unwrap()
    );
    store
        .finish_probe_unit_with_status(&job_id, &fid_s, unit_status, None, error)
        .unwrap();
    if unit_status == "failed" {
        store.finish_probe_job(&job_id, false, error).unwrap();
    } else if unit_status == "cancelled" {
        store
            .cancel_probe_job(&job_id, error.unwrap_or("cancelled"))
            .unwrap();
    }
    job_id
}

fn run_metadata_only_refresh(store: &api::Store, media_id: MediaId, fid: LedgerId) -> String {
    let job_id = format!("job-{}", uuid::Uuid::new_v4());
    let fid_s = fid.to_string();
    let media_s = media_id.to_string();
    assert!(
        store
            .create_probe_job(
                &job_id,
                "media_probe",
                &media_s,
                Some(1),
                &format!("scope:{job_id}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &fid_s,
                    kind: "media_probe",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: false,
                    reuse_media_info_cache: false,
                }],
            )
            .unwrap()
    );
    store
        .finish_probe_unit(&job_id, &fid_s, true, None)
        .unwrap();
    store.finish_probe_job(&job_id, true, None).unwrap();
    job_id
}

fn find_ep_row(diag: &Value, ep: u64) -> &Value {
    diag["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["episode"].as_u64() == Some(ep))
        .expect("episode row must exist")
}

async fn assert_recapture_controls(
    state: &api::ApiState,
    app: &axum::Router,
    lib_id: &str,
    media_id: MediaId,
    (ep1, ep2): (LedgerId, LedgerId),
    ver1: &domain::FileVersion,
    url: &str,
) {
    // Control 1: plain metadata-only refresh MUST NOT shadow a valid verified outcome on E01.
    let verified_job =
        record_terminal_outcome(&state.store(), media_id, Some(1), ep1, ver1, "verified");
    state
        .store()
        .finish_probe_job(&verified_job, true, None)
        .unwrap();
    let _meta_only = run_metadata_only_refresh(&state.store(), media_id, ep1);
    let diag_meta = get_markers(app, url).await;
    let row_meta = find_ep_row(&diag_meta, 1);
    assert_eq!(
        row_meta["detection"]["job_id"], verified_job,
        "plain metadata-only refresh must not shadow valid fingerprint outcome: {diag_meta}"
    );
    assert_eq!(row_meta["detection"]["intro"]["decision"], "verified");

    // Control 2: another episode (E02) still running stays isolated to E02.
    let ep2_row = state.store().file_coverage_by_id(ep2).unwrap().unwrap();
    let ep2_done = record_terminal_outcome(
        &state.store(),
        media_id,
        Some(1),
        ep2,
        &ep2_row.file.version,
        "verified",
    );
    state
        .store()
        .finish_probe_job(&ep2_done, true, None)
        .unwrap();
    let ep2_running = format!("job-{}", uuid::Uuid::new_v4());
    let ep2_s = ep2.to_string();
    assert!(
        state
            .store()
            .create_probe_job(
                &ep2_running,
                "marker_refresh",
                &media_id.to_string(),
                Some(1),
                &format!("scope:{ep2_running}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &ep2_s,
                    kind: "fingerprint",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: true,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    let diag_running = get_markers(app, url).await;
    assert_eq!(
        find_ep_row(&diag_running, 1)["detection"]["job_id"],
        verified_job
    );
    assert_eq!(
        find_ep_row(&diag_running, 2)["detection"]["job_id"],
        ep2_running
    );
    assert_eq!(
        find_ep_row(&diag_running, 2)["detection"]["status"],
        "queued"
    );

    // Control 3: replaced source file on E02 clears stale V1 verified outcome on E02 only.
    let _ep2_v2 = replace_file(
        &state.store(),
        lib_id,
        ep2,
        &ep2_row.file.path,
        b"https://fixture.invalid/ep2-v2.mkv\n",
    );
    let diag_replaced = get_markers(app, url).await;
    assert_eq!(
        find_ep_row(&diag_replaced, 1)["detection"]["job_id"],
        verified_job
    );
    assert_eq!(
        find_ep_row(&diag_replaced, 1)["detection"]["intro"]["decision"],
        "verified"
    );
    assert!(
        find_ep_row(&diag_replaced, 2)["detection"]["intro"].is_null(),
        "replaced E02 must not inherit V1 verified outcome: {diag_replaced}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_version_failed_recapture_reports_latest_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());

    let (lib_id, media_id, ep_ids, _) =
        super::seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2], false);
    let (ep1, ep2) = (ep_ids[0], ep_ids[1]);
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

    // Seed an existing formal marker on E01 to ensure `marker` stays independent of `detection`.
    let ver1 = state
        .store()
        .file_coverage_by_id(ep1)
        .unwrap()
        .unwrap()
        .file
        .version;
    let obs1 = store::SourceObservation {
        file_id: ep1,
        expected: ver1.clone(),
        presence: domain::FilePresence::Present,
    };
    assert!(
        state
            .store()
            .put_file_marker_checked(
                &store::StoredFileMarker {
                    file_id: ep1,
                    version: ver1.clone(),
                    unit: UnitKey::new(1, 1),
                    intro_start_ms: Some(15_000),
                    intro_end_ms: Some(75_000),
                    outro_start_ms: None,
                    outro_end_ms: None,
                    source: "chapter".into(),
                    locked: false,
                    updated_at: 0,
                },
                &[obs1],
            )
            .unwrap()
    );

    // 1. Complete an older refresh with `no_match` on E01 version V1.
    let old_job =
        record_terminal_outcome(&state.store(), media_id, Some(1), ep1, &ver1, "no_match");
    state
        .store()
        .finish_probe_job(&old_job, true, None)
        .unwrap();
    let diag_old = get_markers(&app, &url).await;
    assert_eq!(find_ep_row(&diag_old, 1)["detection"]["job_id"], old_job);
    assert_eq!(
        find_ep_row(&diag_old, 1)["detection"]["intro"]["decision"],
        "no_match"
    );

    // 2. Newer explicit recapture fails in metadata stage without writing outcome.
    let fail_job = create_and_finish_explicit_metadata_attempt(
        &state.store(),
        media_id,
        ep1,
        "failed",
        Some("decode failed"),
    );
    let diag_fail = get_markers(&app, &url).await;
    let row_fail = find_ep_row(&diag_fail, 1);
    assert_eq!(diag_fail["job"]["id"], fail_job);
    assert_eq!(
        row_fail["detection"]["job_id"], fail_job,
        "failed explicit recapture must supersede older no_match: {diag_fail}"
    );
    assert_eq!(row_fail["detection"]["status"], "failed");
    assert_eq!(row_fail["detection"]["error"], "decode failed");
    assert!(row_fail["detection"]["intro"].is_null());
    assert!(row_fail["detection"]["outro"].is_null());
    assert_eq!(row_fail["marker"]["intro_start_ms"], 15_000);

    // 3. Newer explicit recapture cancelled in metadata stage without writing outcome.
    let cancel_job = create_and_finish_explicit_metadata_attempt(
        &state.store(),
        media_id,
        ep1,
        "cancelled",
        Some("manual_cancel"),
    );
    let diag_cancel = get_markers(&app, &url).await;
    let row_cancel = find_ep_row(&diag_cancel, 1);
    assert_eq!(row_cancel["detection"]["job_id"], cancel_job);
    assert_eq!(row_cancel["detection"]["status"], "cancelled");
    assert_eq!(row_cancel["detection"]["error"], "manual_cancel");
    assert!(row_cancel["detection"]["intro"].is_null());
    assert!(row_cancel["detection"]["outro"].is_null());
    assert_eq!(row_cancel["marker"]["intro_start_ms"], 15_000);

    assert_recapture_controls(&state, &app, &lib_id, media_id, (ep1, ep2), &ver1, &url).await;
    state.probe.shutdown_workers().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_explicit_media_probe_job_reports_partial_status_and_count() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());

    let (lib_id, media_id, ep_ids, _) =
        super::seed_tv_library_and_episodes(&state.store(), dir.path(), &[1], false);
    let ep1 = ep_ids[0];
    let fid_s = ep1.to_string();
    let media_s = media_id.to_string();
    let job_id = format!("job-{}", uuid::Uuid::new_v4());
    assert!(
        state
            .store()
            .create_probe_job(
                &job_id,
                "media_probe",
                &media_s,
                Some(1),
                &format!("scope:{job_id}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &fid_s,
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
        .finish_probe_unit_with_status(
            &job_id,
            &fid_s,
            "partial",
            None,
            Some("audio decode partial"),
        )
        .unwrap();

    let markers_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");
    let diag = get_markers(&app, &markers_url).await;
    assert_eq!(diag["job"]["id"], job_id);
    assert_eq!(diag["job"]["status"], "partial");
    assert_eq!(diag["job"]["total"], 1);
    assert_eq!(diag["job"]["completed"], 1);
    assert_eq!(diag["job"]["succeeded"], 0);
    assert_eq!(
        diag["job"]["partial"], 1,
        "markers GET must serialize job.partial: {diag}"
    );
    assert_eq!(diag["job"]["failed"], 0);

    // Control: probe-status projection also exposes `partial` for marker_refresh jobs.
    let refresh_id = format!("job-{}", uuid::Uuid::new_v4());
    assert!(
        state
            .store()
            .create_probe_job(
                &refresh_id,
                "marker_refresh",
                &media_s,
                Some(1),
                &format!("scope:{refresh_id}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &fid_s,
                    kind: "fingerprint",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    state
        .store()
        .finish_probe_unit_with_status(&refresh_id, &fid_s, "partial", None, None)
        .unwrap();
    let status_url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/probe-status?season=1");
    let probe_status = get_markers(&app, &status_url).await;
    assert_eq!(probe_status["job"]["id"], refresh_id);
    // `marker_refresh` classifies partial capture units as job status `failed` while keeping `partial` count.
    assert_eq!(probe_status["job"]["status"], "failed");
    assert_eq!(
        probe_status["job"]["partial"], 1,
        "probe-status GET must serialize job.partial: {probe_status}"
    );
    assert_eq!(probe_status["job"]["failed"], 0);

    state.probe.shutdown_workers().await.unwrap();
}
