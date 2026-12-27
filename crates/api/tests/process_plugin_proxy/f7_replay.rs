//! End-to-end process plugin action replay tests around STRM transition confirmation.

use super::*;

#[tokio::test]
async fn review_f7_strm_action_replay_before_and_after_confirmation() {
    let env = ProxyEnv::new().await;
    let store = env.state.store();
    let root = env.dir.path().join("f7-movies");
    std::fs::create_dir_all(&root).unwrap();
    let lib = store
        .create_library(
            MediaKind::Movie,
            "F7Movies",
            &[root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap();
    env.install_with_refresh_grant(true).await;

    let seed_committed = |name: &str, tid: &str| {
        let mkv = root.join(format!("{name}.mkv"));
        let strm = root.join(format!("{name}.strm"));
        std::fs::write(&mkv, b"fake-video-bytes").unwrap();
        std::fs::write(&strm, "https://example.invalid/f7-play\n").unwrap();
        let media = domain::Media {
            id: domain::MediaId::new(),
            kind: MediaKind::Movie,
            title: name.into(),
            year: Some(2024),
            original_title: None,
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
            aliases: Vec::new(),
        };
        store.insert_media(&media).unwrap();
        let fid = domain::LedgerId::new();
        publish_fixture_file(
            &store,
            &FixtureFile {
                file_id: Some(fid),
                media_id: media.id,
                path: mkv.to_string_lossy().into_owned(),
                season: None,
                episode: None,
                resolution: Some("1080p".into()),
                codec: Some("h264".into()),
                hdr: None,
                quality_source: domain::QualitySource::Probe,
                confidence: domain::Confidence::High,
                filter_score: Some(80),
                source_path: None,
                transfer_mode: Some("copy".into()),
            },
        )
        .unwrap();
        let rel = format!("{name}.mkv");
        let lib_id: domain::LibraryId = lib.id.parse().unwrap();
        let lkp = store
            .resolve_strm_transition_target(lib_id, None, &rel)
            .unwrap();
        let (mo, ms) = (
            std::fs::metadata(&mkv).unwrap(),
            std::fs::metadata(&strm).unwrap(),
        );
        let obs = library::observe_source(&strm).unwrap();
        #[cfg(unix)]
        let ids = |m: &std::fs::Metadata| {
            use std::os::unix::fs::MetadataExt;
            (
                m.dev(),
                m.ino(),
                m.mtime()
                    .saturating_mul(1_000_000_000)
                    .saturating_add(m.mtime_nsec()),
            )
        };
        #[cfg(not(unix))]
        let ids = |_: &std::fs::Metadata| (0u64, 0u64, 0i64);
        let ((od, oi, om), (sd, si, sm)) = (ids(&mo), ids(&ms));
        store
            .register_pending_strm_transition(
                &store::library_write::RegisterPendingStrmTransition {
                    transition_id: tid.into(),
                    library_id: lib_id,
                    config_revision: lkp.config_revision,
                    file_id: fid,
                    expected: lkp.file.version.clone(),
                    old_size: mo.len(),
                    old_device: od,
                    old_inode: oi,
                    old_mtime_ns: om,
                    temp_path: std::path::PathBuf::new(),
                    strm_path: strm.clone(),
                    strm_size: ms.len(),
                    strm_device: sd,
                    strm_inode: si,
                    strm_mtime_ns: sm,
                    strm_source_version: obs.source_version,
                    strm_content_digest: obs.content_digest,
                    delete_local: true,
                    created_at_ms: 1000,
                },
            )
            .unwrap();
        store.commit_pending_strm_transition(tid).unwrap();
        (fid, strm, rel, lkp.file.version)
    };

    // Case 1: unconfirmed valid -> no receipt; after confirm -> single Duplicate receipt; re-drain -> 0.
    let (fid1, _, rel1, ver1) = seed_committed("Valid", "tx-proxy-valid");
    df_emit(
        &env,
        json!({"action_id":"f7-valid","kind":"replace_with_strm","library_id":lib.id,"relative_path":rel1,"file_id":fid1,"file_revision":ver1.revision,"source_version":ver1.source_version,"strm_url":"https://example.invalid/f7-play","delete_local":true}),
    )
    .await;
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "f7-valid")
            .unwrap()
            .is_none()
    );
    api::strm_transition::recover_pending_strm_transitions(&env.state).unwrap();
    let d1 = api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
        .await
        .unwrap();
    assert_eq!(d1, 1);
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "f7-valid")
            .unwrap()
            .map(|r| r.outcome),
        Some(store::plugins::PluginActionOutcome::Duplicate)
    );
    assert_eq!(
        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
            .await
            .unwrap(),
        0
    );

    // Case 2: unconfirmed replaced externally -> no receipt; recover reverts; replay yields Rejected.
    let (fid2, strm2, rel2, ver2) = seed_committed("Ext", "tx-proxy-ext");
    let ext = strm2.with_extension("ext");
    std::fs::write(&ext, "https://example.invalid/f7-play\n").unwrap();
    std::fs::rename(&ext, &strm2).unwrap();
    df_emit(
        &env,
        json!({"action_id":"f7-ext","kind":"replace_with_strm","library_id":lib.id,"relative_path":rel2,"file_id":fid2,"file_revision":ver2.revision,"source_version":ver2.source_version,"strm_url":"https://example.invalid/f7-play","delete_local":true}),
    )
    .await;
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "f7-ext")
            .unwrap()
            .is_none()
    );
    api::strm_transition::recover_pending_strm_transitions(&env.state).unwrap();
    let _ = api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
        .await
        .unwrap();
    assert_eq!(
        store
            .get_action_receipt(PLUGIN_ID, "f7-ext")
            .unwrap()
            .map(|r| r.outcome),
        Some(store::plugins::PluginActionOutcome::Rejected)
    );
    assert_eq!(
        std::fs::read_to_string(&strm2).unwrap(),
        "https://example.invalid/f7-play\n"
    );
    env.state.plugins().process_supervisor().stop_all().await;
}
