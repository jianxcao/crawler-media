use super::*;

#[test]
fn round3_partial_manifest_host_evidence_still_rejects_replaced_and_bystander_files() {
    let stage_dir = tempfile::tempdir_in("/tmp").unwrap();
    let dl = Arc::new(downloader::MemoryDownloader::new(stage_dir.path()));
    let (_dir, state) = make_state(dl);
    seed_plugin(&state.store, "cm.boost");
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    let maps = vec![PathMap::new("/downloads", stage_dir.path())];
    seed_downloader_row(&state.store, dl_id, maps.clone());

    let file_a = stage_dir.path().join("present.mkv");
    let file_b = stage_dir.path().join("missing_at_delete.mkv");
    std::fs::write(&file_a, b"original-a").unwrap();

    // Multi-file torrent: file_a present, file_b missing -> manifest_complete == false!
    let fset = TaskFileSet {
        save_path: "/downloads".into(),
        files: vec![
            TaskFileEntry {
                path: PathBuf::from("present.mkv"),
                length: 10,
                complete: true,
            },
            TaskFileEntry {
                path: PathBuf::from("missing_at_delete.mkv"),
                length: 10,
                complete: true,
            },
        ],
        total_bytes: 20,
        claimed_by_app: false,
        tags: vec!["cm-op:partial-ev".into()],
        category: None,
    };
    let manifest = build_delete_manifest(&fset, &maps);
    assert!(!manifest.evidence.manifest_complete);
    assert_eq!(manifest.evidence.files.len(), 1);
    assert_eq!(manifest.evidence.unverifiable.len(), 1);

    let hash = "6767676767676767676767676767676767676767";
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-partial-ev",
        "cm-op:partial-ev",
        hash,
        BoostTaskState::Seeding,
        Some("memory|memory"),
        None,
        None,
    );
    let completed = json!({
        "save_path": manifest.save_path,
        "allowed_roots": manifest.allowed_roots,
        "paths": manifest.paths,
        "delete_intent": {
            "status": "completed",
            "delete_files": false,
            "expected_retained_bytes": 1024,
            "ownership_tag": "cm-op:partial-ev",
            "info_hash": hash,
            "endpoint_fingerprint": "memory|memory",
            "host_evidence": manifest.evidence,
        }
    })
    .to_string();
    let ret = state
        .store
        .mark_boost_task_retained_with_paths("tf-partial-ev", 1, 1024, Some(&completed), 150)
        .unwrap();

    // Bystander writes a new file at file_b (which was unverifiable/missing at delete_task)!
    std::fs::write(&file_b, b"bystander-file-b").unwrap();

    let targets = [store::plugins::PluginGrantScope::Global];
    let prep = serde_json::to_vec(&json!({
        "targets": [{ "task_id": "tf-partial-ev", "expected_revision": ret.revision }]
    }))
    .unwrap();
    let step = execute_prepare_cleanup(
        &state,
        None,
        "cm.boost",
        &targets,
        &prep,
        200,
        ManualPreview,
    );
    assert!(
        matches!(step, ExternalEffectStep::Rejected { ref phase } if phase == "file-identity-mismatch"),
        "incomplete host_evidence must still reject bystander file at unverifiable path, got {step:?}"
    );
    assert_eq!(std::fs::read(&file_b).unwrap(), b"bystander-file-b");
}
