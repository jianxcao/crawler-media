use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use domain::{
    Confidence, FileVersion, LedgerId, Media, MediaId, MediaKind, QualitySource, UnitKey,
};
use serde_json::Value;
use store::{ProbeJobUnitSpec, ScannedLedger};
use tower::ServiceExt;

use super::{ControllableFingerprint, common, test_state};

fn seed_tv_library(
    store: &api::Store,
    root: &Path,
    title: &str,
    files: &[(&str, &[u8], UnitKey)],
) -> (String, MediaId, Vec<(LedgerId, PathBuf)>) {
    let lib_root = root.join(format!("tv_{title}"));
    std::fs::create_dir_all(&lib_root).unwrap();
    let lib = store
        .create_library(
            MediaKind::Tv,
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
            kind: MediaKind::Tv,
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
    let mut out = Vec::with_capacity(files.len());
    let mut scanned = Vec::with_capacity(files.len());
    for (filename, bytes, unit) in files {
        let path = lib_root.join(filename);
        std::fs::write(&path, bytes).unwrap();
        let fid = LedgerId::new();
        let sv = api::fingerprint_job::current_source_version(&path);
        scanned.push(ScannedLedger {
            file_id: fid,
            media_id,
            path: path.to_string_lossy().into_owned(),
            units: vec![*unit],
            resolution: Some("1080p".into()),
            codec: None,
            hdr: None,
            quality_source: QualitySource::Release,
            confidence: Confidence::High,
            filter_score: None,
            source_version: sv,
            source_digest: None,
            size_bytes: Some(bytes.len() as i64),
            created_ns: None,
            modified_ns: None,
            artwork: Default::default(),
            observations: Vec::new(),
        });
        out.push((fid, path));
    }
    store.insert_scanned_files(&scanned, 1).unwrap();
    (lib.id, media_id, out)
}

fn create_explicit_metadata_job(
    store: &api::Store,
    media_id: MediaId,
    fid: LedgerId,
    season: u32,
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
                Some(season),
                &format!("scope:{job_id}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &fid_s,
                    kind: "tv",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: false,
                }],
            )
            .unwrap()
    );
    job_id
}

fn replace_source_with_version(
    store: &api::Store,
    lib_id: &str,
    fid: LedgerId,
    source_version: String,
    size_bytes: u64,
) -> FileVersion {
    let prev = store
        .file_coverage_by_id(fid)
        .unwrap()
        .unwrap()
        .file
        .version;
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
                source_version,
                content_digest: None,
                size_bytes: Some(size_bytes),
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

fn episode_row_for_file(payload: &Value, fid: LedgerId) -> Value {
    let fid_s = fid.to_string();
    payload["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["file_id"] == fid_s)
        .cloned()
        .expect("episode row for file_id must exist")
}

async fn assert_revision_source_and_multifile_controls(dir: &Path) {
    let state = test_state(dir, ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_id, media_id, files) = seed_tv_library(
        &state.store(),
        dir,
        "R15Controls",
        &[
            ("Show.S01E01.A.strm", b"v1-a", UnitKey::new(1, 1)),
            ("Show.S01E01.B.strm", b"v1-b", UnitKey::new(1, 1)),
        ],
    );
    let (fid_a, _) = &files[0];
    let (fid_b, _) = &files[1];
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

    // Both files fail in metadata stage on V1.
    let job_a = create_explicit_metadata_job(&state.store(), media_id, *fid_a, 1);
    state
        .store()
        .finish_probe_unit(&job_a, &fid_a.to_string(), false, Some("decode-a-v1"))
        .unwrap();
    let job_b = create_explicit_metadata_job(&state.store(), media_id, *fid_b, 1);
    state
        .store()
        .finish_probe_unit(&job_b, &fid_b.to_string(), false, Some("decode-b-v1"))
        .unwrap();

    // Revision-only change on file A (same source_version, bumped revision).
    let ver_a1 = state
        .store()
        .file_coverage_by_id(*fid_a)
        .unwrap()
        .unwrap()
        .file
        .version;
    let ver_a2 = replace_source_with_version(
        &state.store(),
        &lib_id,
        *fid_a,
        ver_a1.source_version.clone(),
        4,
    );
    assert_ne!(ver_a2.revision, ver_a1.revision);
    assert_eq!(ver_a2.source_version, ver_a1.source_version);

    let after_rev = get_markers(&app, &url).await;
    assert!(
        episode_row_for_file(&after_rev, *fid_a)["detection"].is_null(),
        "revision-only change must not inherit previous failure: {after_rev}"
    );
    assert_eq!(
        episode_row_for_file(&after_rev, *fid_b)["detection"]["error"],
        "decode-b-v1",
        "sibling file on same episode must keep its own V1 failure"
    );

    // Source-version-only mismatch check (same revision, different source_version).
    let ver_b = state
        .store()
        .file_coverage_by_id(*fid_b)
        .unwrap()
        .unwrap()
        .file
        .version;
    let changed_sv = FileVersion {
        revision: ver_b.revision,
        source_version: format!("{}-other", ver_b.source_version),
    };
    assert!(
        state
            .store()
            .latest_probe_unit_for_ledger_version(&fid_b.to_string(), &changed_sv)
            .unwrap()
            .is_none(),
        "source_version-only change must not match previous unit"
    );

    // Plain metadata-only refresh on file A (V2) must stay filtered out.
    let meta_only_job = format!("job-{}", uuid::Uuid::new_v4());
    assert!(
        state
            .store()
            .create_probe_job(
                &meta_only_job,
                "media_probe",
                &media_id.to_string(),
                Some(1),
                &format!("scope:{meta_only_job}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &fid_a.to_string(),
                    kind: "tv",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: false,
                    reuse_media_info_cache: false,
                }],
            )
            .unwrap()
    );
    state
        .store()
        .finish_probe_unit(&meta_only_job, &fid_a.to_string(), false, Some("meta-only"))
        .unwrap();
    let after_meta = get_markers(&app, &url).await;
    assert!(episode_row_for_file(&after_meta, *fid_a)["detection"].is_null());

    // Cancelled same-version explicit recapture on file A (V2) must remain visible.
    let cancel_job = create_explicit_metadata_job(&state.store(), media_id, *fid_a, 1);
    let summary = state
        .store()
        .cancel_fingerprint_probe_work(
            &store::FingerprintCancelScope {
                file_id: Some(fid_a.to_string()),
                include_running: true,
                ..Default::default()
            },
            "cancelled-v2",
        )
        .unwrap();
    assert_eq!(summary.cancelled_units, 1);
    let after_cancel = get_markers(&app, &url).await;
    let row_a = episode_row_for_file(&after_cancel, *fid_a);
    assert_eq!(row_a["detection"]["job_id"], cancel_job);
    assert_eq!(row_a["detection"]["status"], "cancelled");
    assert_eq!(row_a["detection"]["error"], "cancelled-v2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_does_not_inherit_unversioned_failure() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());

    let (lib_id, media_id, files) = seed_tv_library(
        &state.store(),
        dir.path(),
        "R15FailVer",
        &[("R15FailVer.S01E01.strm", b"v1-payload", UnitKey::new(1, 1))],
    );
    let (fid, path) = &files[0];
    let fid_s = fid.to_string();
    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1");

    // 1. V1 explicit recapture fails in metadata stage (detection_outcome_json is NULL).
    let job_v1 = create_explicit_metadata_job(&state.store(), media_id, *fid, 1);
    state
        .store()
        .finish_probe_unit(&job_v1, &fid_s, false, Some("decode-v1"))
        .unwrap();

    let diag_v1 = get_markers(&app, &url).await;
    let old_row = episode_row_for_file(&diag_v1, *fid);
    assert_eq!(old_row["detection"]["job_id"], job_v1);
    assert_eq!(old_row["detection"]["status"], "failed");
    assert_eq!(old_row["detection"]["error"], "decode-v1");

    // 2. Replace file source to V2 -> new file_version, detection MUST be null.
    std::fs::write(path, b"v2-payload-longer").unwrap();
    let sv2 = api::fingerprint_job::current_source_version(path);
    let _ver_v2 = replace_source_with_version(&state.store(), &lib_id, *fid, sv2, 17);

    let diag_v2 = get_markers(&app, &url).await;
    let new_row = episode_row_for_file(&diag_v2, *fid);
    assert_eq!(old_row["detection"]["error"], "decode-v1");
    assert_ne!(new_row["file_version"], old_row["file_version"]);
    assert!(
        new_row["detection"].is_null(),
        "V2 must not inherit V1 metadata failure: {new_row}"
    );

    // 3. Reopen Store on same directory -> V2 detection is still null.
    drop(app);
    drop(state);
    let reopened = test_state(dir.path(), ControllableFingerprint::fast());
    let reopened_app = api::router(reopened.clone());
    let diag_reopen = get_markers(&reopened_app, &url).await;
    let reopen_row = episode_row_for_file(&diag_reopen, *fid);
    assert_eq!(reopen_row["file_version"], new_row["file_version"]);
    assert!(
        reopen_row["detection"].is_null(),
        "V2 must remain clean after Store reopen: {reopen_row}"
    );

    // 4. Start V2 detection -> active V2 job is visible; then V2 fails -> V2's own error is visible.
    let job_v2 = create_explicit_metadata_job(&reopened.store(), media_id, *fid, 1);
    let diag_active = get_markers(&reopened_app, &url).await;
    let active_row = episode_row_for_file(&diag_active, *fid);
    assert_eq!(active_row["detection"]["job_id"], job_v2);
    assert_eq!(active_row["detection"]["status"], "queued");

    reopened
        .store()
        .finish_probe_unit(&job_v2, &fid_s, false, Some("decode-v2"))
        .unwrap();
    let diag_v2_fail = get_markers(&reopened_app, &url).await;
    let failed_v2_row = episode_row_for_file(&diag_v2_fail, *fid);
    assert_eq!(failed_v2_row["detection"]["job_id"], job_v2);
    assert_eq!(failed_v2_row["detection"]["status"], "failed");
    assert_eq!(failed_v2_row["detection"]["error"], "decode-v2");

    // 5. Controls: revision-only, source_version-only, metadata-only, cancel, multi-file.
    let ctrl_dir = tempfile::tempdir_in("/tmp").unwrap();
    assert_revision_source_and_multifile_controls(ctrl_dir.path()).await;
}
