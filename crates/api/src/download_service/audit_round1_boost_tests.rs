use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use domain::{DownloaderId, Torrent};
use downloader::{
    ClientSubmitResult, DiskSpaceInfo, DiskSpaceStatus, Downloader, DownloaderError, PathMap,
    SubmitOptions, SubmitPayload, TaskFileEntry, TaskFileSet, TaskSnapshot,
};
use serde_json::json;
use store::download_operations::BoostTaskState;

use super::audit_round1_tests::{
    make_state, seed_boost_task_and_owner, seed_downloader_row, seed_plugin,
};
use super::plugin_command_cleanup::{execute_delete_files, execute_prepare_cleanup};
use super::plugin_command_ops::execute_downloader_command_step;
use super::task_delete_boost::{build_delete_manifest, parse_delete_intent};
use crate::plugins::boost::config::BoostConfig;
use crate::plugins::boost::cycle_submit::check_boost_payload_guards;
use crate::plugins::{ExternalEffectStep, PluginEffectContext};

#[test]
fn cycle_sync_settles_staged_pending_and_awaiting_delete_intents() {
    let stage_dir = tempfile::tempdir_in("/tmp").unwrap();
    let dl = Arc::new(downloader::MemoryDownloader::new(stage_dir.path()));
    let (_dir, state) = make_state(dl);
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    let file_a = stage_dir.path().join("keep.mkv");
    std::fs::write(&file_a, b"keep-on-disk").unwrap();
    let file_b = stage_dir.path().join("gone.mkv");
    std::fs::write(&file_b, b"will-disappear").unwrap();
    let maps = vec![PathMap::new("/downloads", stage_dir.path())];
    seed_downloader_row(&state.store, dl_id, maps.clone());

    let hash_a = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-pending-keep",
        "cm-op:pending-keep",
        hash_a,
        BoostTaskState::Seeding,
        Some("memory|memory"),
        None,
        None,
    );
    let fset_a = TaskFileSet {
        save_path: "/downloads".into(),
        files: vec![TaskFileEntry {
            path: PathBuf::from("keep.mkv"),
            length: 12,
            complete: true,
        }],
        total_bytes: 12,
        claimed_by_app: false,
        tags: vec!["cm-op:pending-keep".into()],
        category: None,
    };
    let manifest_a = build_delete_manifest(&fset_a, &maps);
    let intent_a_json = json!({
        "save_path": manifest_a.save_path,
        "allowed_roots": manifest_a.allowed_roots,
        "paths": manifest_a.paths,
        "delete_intent": {
            "status": "pending",
            "delete_files": false,
            "expected_retained_bytes": 1024,
            "ownership_tag": "cm-op:pending-keep",
            "info_hash": hash_a,
            "endpoint_fingerprint": "memory|memory",
            "host_evidence": manifest_a.evidence,
        }
    })
    .to_string();
    state
        .store
        .stage_boost_task_delete_intent("tf-pending-keep", 1, &intent_a_json, 150)
        .unwrap();

    let hash_b = "ffffffffffffffffffffffffffffffffffffffff";
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-awaiting-del",
        "cm-op:awaiting-del",
        hash_b,
        BoostTaskState::Seeding,
        Some("memory|memory"),
        None,
        None,
    );
    let fset_b = TaskFileSet {
        save_path: "/downloads".into(),
        files: vec![TaskFileEntry {
            path: PathBuf::from("gone.mkv"),
            length: 14,
            complete: true,
        }],
        total_bytes: 14,
        claimed_by_app: false,
        tags: vec!["cm-op:awaiting-del".into()],
        category: None,
    };
    let manifest_b = build_delete_manifest(&fset_b, &maps);
    let pending_b_json = json!({
        "save_path": manifest_b.save_path,
        "allowed_roots": manifest_b.allowed_roots,
        "paths": manifest_b.paths,
        "delete_intent": {
            "status": "pending",
            "delete_files": true,
            "expected_retained_bytes": 1024,
            "ownership_tag": "cm-op:awaiting-del",
            "info_hash": hash_b,
            "endpoint_fingerprint": "memory|memory",
            "host_evidence": manifest_b.evidence,
        }
    })
    .to_string();
    let staged_b = state
        .store
        .stage_boost_task_delete_intent("tf-awaiting-del", 1, &pending_b_json, 145)
        .unwrap();
    let awaiting_b_json = json!({
        "save_path": manifest_b.save_path,
        "allowed_roots": manifest_b.allowed_roots,
        "paths": manifest_b.paths,
        "delete_intent": {
            "status": "awaiting_file_removal",
            "delete_files": true,
            "expected_retained_bytes": 1024,
            "ownership_tag": "cm-op:awaiting-del",
            "info_hash": hash_b,
            "endpoint_fingerprint": "memory|memory",
            "host_evidence": manifest_b.evidence,
        }
    })
    .to_string();
    state
        .store
        .finalize_boost_task_retained_from_intent(
            "tf-awaiting-del",
            Some(staged_b.revision),
            1024,
            &awaiting_b_json,
            150,
        )
        .unwrap();
    std::fs::remove_file(&file_b).unwrap();

    let tasks = state.store.list_active_boost_task_facts().unwrap();
    let updated =
        crate::plugins::boost::cycle_sync::sync_live_task_facts(&state, dl_id, &tasks, 200);
    assert_eq!(updated, 2, "both intent-bearing tasks must settle");

    let after_a = state
        .store
        .get_boost_task_fact("tf-pending-keep")
        .unwrap()
        .unwrap();
    assert_eq!(after_a.state, BoostTaskState::RetainedOnly);
    assert_eq!(after_a.retained_bytes, 1024);

    let after_b = state
        .store
        .get_boost_task_fact("tf-awaiting-del")
        .unwrap()
        .unwrap();
    assert_eq!(after_b.state, BoostTaskState::Cleaned);
    assert_eq!(after_b.retained_bytes, 0);
}

#[test]
fn effective_boost_quota_always_enforces_cfg_max_active() {
    let cfg = BoostConfig {
        max_active: 5,
        ..BoostConfig::default()
    };
    let (_, max_active_default) =
        super::boost::effective_boost_quota(&cfg, &super::BoostLimits::default());
    assert_eq!(max_active_default, Some(5));

    let (_, max_active_clamped) = super::boost::effective_boost_quota(
        &cfg,
        &super::BoostLimits {
            max_active: Some(3),
            ..Default::default()
        },
    );
    assert_eq!(max_active_clamped, Some(3));
}

struct PerSubmitDiskDownloader {
    default_free: u64,
    override_free: Option<u64>,
}

impl Downloader for PerSubmitDiskDownloader {
    fn disk_free_space(&self) -> Result<DiskSpaceInfo, DownloaderError> {
        Ok(DiskSpaceInfo {
            available_bytes: Some(self.default_free),
            root_path: None,
            status: DiskSpaceStatus::Available,
        })
    }

    fn disk_free_space_for_submit(
        &self,
        save_path: Option<&str>,
        _category: Option<&str>,
    ) -> Result<Vec<DiskSpaceInfo>, DownloaderError> {
        if save_path.is_some() {
            return Ok(self
                .override_free
                .map(|bytes| {
                    vec![DiskSpaceInfo {
                        available_bytes: Some(bytes),
                        root_path: None,
                        status: DiskSpaceStatus::Available,
                    }]
                })
                .unwrap_or_default());
        }
        self.disk_free_space().map(|r| vec![r])
    }

    fn submit_verified(
        &self,
        _: &SubmitPayload,
        _: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        unreachable!()
    }

    fn completed_files(&self, _: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        unreachable!()
    }

    fn task_snapshots(&self) -> Result<Vec<TaskSnapshot>, DownloaderError> {
        Ok(vec![])
    }
}

#[test]
fn boost_payload_guards_check_per_submit_disk_free_space() {
    let dl = Arc::new(PerSubmitDiskDownloader {
        default_free: 100 * 1024 * 1024 * 1024,
        override_free: Some(100),
    });
    let (_dir, state) = make_state(dl.clone());
    let dl_id = DownloaderId::new();
    let guard = |plugin_id, save_path| {
        check_boost_payload_guards(
            &state,
            dl.as_ref(),
            Some(1024),
            plugin_id,
            dl_id,
            "op-1",
            1024,
            0,
            0,
            save_path,
            Some("boost"),
        )
    };
    assert_eq!(
        guard("cm.boost", Some("/other-volume/boost")).map(|(code, _)| code),
        Some("insufficient_disk_space"),
        "override volume with 100B free must reject 1024B torrent"
    );
    assert_eq!(guard("cm.boost", None), None);
    // Invalid lookup key makes the real Store return an error without damaging the fixture.
    assert!(
        state
            .store
            .get_boost_snapshot_for_plugin("", &[], &[dl_id])
            .is_err()
    );
    assert_eq!(
        guard("", None).map(|(code, _)| code),
        Some("reservation_unavailable")
    );
}

#[test]
fn builtin_site_profile_ids_stay_in_sync_with_indexer_registry() {
    let snapshot = indexer::RegistrySnapshot::builtin().unwrap();
    let pkg_ids: HashSet<&str> = plugin_package::BUILTIN_SITE_PROFILE_IDS
        .iter()
        .copied()
        .collect();
    for profile in snapshot.profiles() {
        assert!(
            pkg_ids.contains(profile.id.as_str()),
            "builtin indexer profile `{}` missing from plugin_package::BUILTIN_SITE_PROFILE_IDS",
            profile.id
        );
    }
}

#[test]
fn round2_unverifiable_or_replaced_blocks_prepare_cleanup_and_protects_replacement_file() {
    let stage_dir = tempfile::tempdir_in("/tmp").unwrap();
    let dl = Arc::new(downloader::MemoryDownloader::new(stage_dir.path()));
    let (_dir, state) = make_state(dl);
    seed_plugin(&state.store, "cm.boost");
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    let maps = vec![PathMap::new("/downloads", stage_dir.path())];
    seed_downloader_row(&state.store, dl_id, maps.clone());

    let file = stage_dir.path().join("replaced.mkv");
    std::fs::write(&file, b"original-boost").unwrap();
    let hash = "1212121212121212121212121212121212121212";
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-replaced",
        "cm-op:replaced",
        hash,
        BoostTaskState::Seeding,
        Some("memory|memory"),
        None,
        None,
    );
    let fset = TaskFileSet {
        save_path: "/downloads".into(),
        files: vec![TaskFileEntry {
            path: PathBuf::from("replaced.mkv"),
            length: 14,
            complete: true,
        }],
        total_bytes: 14,
        claimed_by_app: false,
        tags: vec!["cm-op:replaced".into()],
        category: None,
    };
    let manifest = build_delete_manifest(&fset, &maps);
    let pending = json!({
        "save_path": manifest.save_path,
        "allowed_roots": manifest.allowed_roots,
        "paths": manifest.paths,
        "delete_intent": {
            "status": "pending",
            "delete_files": true,
            "expected_retained_bytes": 1024,
            "ownership_tag": "cm-op:replaced",
            "info_hash": hash,
            "endpoint_fingerprint": "memory|memory",
            "host_evidence": manifest.evidence,
        }
    })
    .to_string();
    state
        .store
        .stage_boost_task_delete_intent("tf-replaced", 1, &pending, 150)
        .unwrap();

    // Replace the file on disk with a different user file.
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, b"precious-user-file-do-not-delete").unwrap();

    let tasks = state.store.list_active_boost_task_facts().unwrap();
    let updated =
        crate::plugins::boost::cycle_sync::sync_live_task_facts(&state, dl_id, &tasks, 200);
    assert_eq!(updated, 1);
    let after = state
        .store
        .get_boost_task_fact("tf-replaced")
        .unwrap()
        .unwrap();
    assert_eq!(after.state, BoostTaskState::RetainedOnly);
    assert_eq!(after.retained_bytes, 1024);

    // prepare-cleanup MUST reject because UnverifiableOrReplaced cleared paths & blocked cleanup!
    let targets = [store::plugins::PluginGrantScope::Global];
    let prep_raw = serde_json::to_vec(&json!({
        "targets": [{ "task_id": "tf-replaced", "expected_revision": after.revision }]
    }))
    .unwrap();
    let step = execute_prepare_cleanup(&state, "cm.boost", &targets, &prep_raw, 210);
    assert!(
        matches!(step, ExternalEffectStep::Rejected { ref phase } if phase == "manual-cleanup-required"),
        "replaced file must block prepare-cleanup, got {step:?}"
    );
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"precious-user-file-do-not-delete"
    );
}

fn assert_missing_root_rejected(
    state: &crate::management::ApiState,
    dl_id: DownloaderId,
    root: &std::path::Path,
) {
    let file_nr = root.join("noroot.mkv");
    std::fs::write(&file_nr, b"nnnn").unwrap();
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-noroot",
        "cm-op:noroot",
        "2323232323232323232323232323232323232323",
        BoostTaskState::Seeding,
        Some("memory|memory"),
        None,
        None,
    );
    let no_root_json = json!({ "paths": [&file_nr] }).to_string();
    let ret_nr = state
        .store
        .mark_boost_task_retained_with_paths("tf-noroot", 1, 1024, Some(&no_root_json), 150)
        .unwrap();
    let targets = [store::plugins::PluginGrantScope::Global];
    let prep_nr = serde_json::to_vec(&json!({
        "targets": [{ "task_id": "tf-noroot", "expected_revision": ret_nr.revision }]
    }))
    .unwrap();
    let step_nr = execute_prepare_cleanup(state, "cm.boost", &targets, &prep_nr, 200);
    assert!(
        matches!(step_nr, ExternalEffectStep::Rejected { ref phase } if phase == "manual-cleanup-required"),
        "prepare-cleanup must fail closed when roots is empty, got {step_nr:?}"
    );
}

#[test]
fn round2_prepare_cleanup_rejects_bystander_on_expired_partial_delete_and_empty_roots() {
    let stage_dir = tempfile::tempdir_in("/tmp").unwrap();
    let dl = Arc::new(downloader::MemoryDownloader::new(stage_dir.path()));
    let (_dir, state) = make_state(dl);
    let plugin_gen = seed_plugin(&state.store, "cm.boost");
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    let file_a = stage_dir.path().join("part_a.mkv");
    let file_b = stage_dir.path().join("part_b.mkv");
    std::fs::write(&file_a, b"aaaa").unwrap();
    std::fs::write(&file_b, b"bbbb").unwrap();

    assert_missing_root_rejected(&state, dl_id, stage_dir.path());
    let targets = [store::plugins::PluginGrantScope::Global];
    // Expired CleanupPlanned with prior_deleted_paths MUST reject bystander file at deleted path.
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-partial",
        "cm-op:partial",
        "3434343434343434343434343434343434343434",
        BoostTaskState::Seeding,
        Some("memory|memory"),
        None,
        None,
    );
    let ret_json = super::audit_round1_tests::retained_json(
        &state.store,
        "tf-partial",
        stage_dir.path(),
        &[&file_a, &file_b],
    );
    let ret = state
        .store
        .mark_boost_task_retained_with_paths("tf-partial", 1, 1024, Some(&ret_json), 150)
        .unwrap();
    let prep1 = serde_json::to_vec(&json!({
        "targets": [{ "task_id": "tf-partial", "expected_revision": ret.revision }],
        "ttl_secs": 10
    }))
    .unwrap();
    let ExternalEffectStep::Succeeded {
        result: Some(bytes1),
    } = execute_prepare_cleanup(&state, "cm.boost", &targets, &prep1, 200)
    else {
        panic!("initial prepare should succeed");
    };
    let val1: serde_json::Value = serde_json::from_slice(&bytes1).unwrap();
    let handle1 = val1["plan_handle"].as_str().unwrap();
    let rev1 = val1["revision"].as_i64().unwrap();

    // Simulate partial deletion of file_a recorded in cleanup_progress_json, then plan expiry,
    // then bystander writes a new file at file_a!
    let canon_a = std::fs::canonicalize(&file_a).unwrap();
    std::fs::remove_file(&file_a).unwrap();
    let prog = json!({ "status": "deleting", "deleted_paths": [canon_a], "deleted_count": 1, "total_targets": 2 }).to_string();
    state
        .store
        .record_boost_cleanup_progress(handle1, rev1, &prog, 202)
        .unwrap();
    std::fs::write(&file_a, b"bystander-new-file").unwrap();

    // Re-prepare after expiry (now=300 > 210) MUST reject because bystander occupies already-deleted path!
    let prep2 = serde_json::to_vec(&json!({
        "targets": [{ "task_id": "tf-partial", "expected_revision": rev1 }]
    }))
    .unwrap();
    let step2 = execute_prepare_cleanup(&state, "cm.boost", &targets, &prep2, 300);
    assert!(
        matches!(step2, ExternalEffectStep::Rejected { ref phase } if phase == "file-identity-mismatch"),
        "bystander at previously deleted path must reject re-prepare, got {step2:?}"
    );
    assert_eq!(std::fs::read(&file_a).unwrap(), b"bystander-new-file");

    // Also verify execute_delete_files fails closed when a plan lacks file_identities.
    let no_id_handle = "no-identities-plan";
    let no_id_rev = state
        .store
        .prepare_boost_cleanup_plan(&store::PrepareBoostCleanupPlanInput {
            task_fact_id: "tf-partial".into(),
            expected_revision: rev1,
            cleanup_plan_handle: no_id_handle.into(),
            cleanup_plan_json: ret_json,
            ttl_secs: 600,
            now_utc: 305,
        })
        .unwrap()
        .revision;
    let del_raw = serde_json::to_vec(&json!({
        "host_file_plan_handle": no_id_handle,
        "revision": no_id_rev,
    }))
    .unwrap();
    let cause = store::plugins::PluginCommandCause::root("test");
    let subject = store::plugins::PluginSubject::Task {
        plugin_id: "cm.boost".into(),
        task_id: "boost.cycle".into(),
    };
    let ctx = PluginEffectContext {
        operation_id: domain::PluginOperationId::new(),
        plugin_id: Some("cm.boost"),
        kind: "downloader.delete-files",
        attempt: 1,
        generation: Some(plugin_gen),
        subject: &subject,
        canonical_method: "GUEST-CMD",
        targets: &targets,
        cause: &cause,
        payload: Some(&del_raw),
        now: 310,
    };
    let step_no_id = execute_delete_files(&state, &ctx, "cm.boost", &del_raw);
    assert!(
        matches!(step_no_id, ExternalEffectStep::Rejected { ref phase } if phase == "manual-cleanup-required"),
        "missing file_identities must fail closed, got {step_no_id:?}"
    );
}

#[test]
fn round2_cycle_sync_skips_endpoint_mismatch_without_cleaning_active_task() {
    let stage_dir = tempfile::tempdir_in("/tmp").unwrap();
    let dl = Arc::new(downloader::MemoryDownloader::new(stage_dir.path()));
    let (_dir, state) = make_state(dl);
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-other-ep",
        "cm-op:other-ep",
        "4545454545454545454545454545454545454545",
        BoostTaskState::Seeding,
        Some("qbittorrent|http://other-host:8080"),
        None,
        None,
    );
    let tasks = state.store.list_active_boost_task_facts().unwrap();
    let updated =
        crate::plugins::boost::cycle_sync::sync_live_task_facts(&state, dl_id, &tasks, 200);
    assert_eq!(updated, 0, "mismatched endpoint must not touch active task");
    let after = state
        .store
        .get_boost_task_fact("tf-other-ep")
        .unwrap()
        .unwrap();
    assert_eq!(after.state, BoostTaskState::Seeding);
    assert_eq!(after.occupied_bytes, 1024);
    let own = state
        .store
        .get_download_ownership(dl_id, "cm-op:other-ep")
        .unwrap()
        .unwrap();
    assert_eq!(
        own.ownership_state,
        store::download_operations::DownloadOwnershipState::Owned
    );
}

struct PinnedControlStub {
    query: downloader::ClientTaskQuery,
    paused_by_hash: parking_lot::Mutex<Vec<String>>,
    paused_by_instance: parking_lot::Mutex<Vec<(String, String, Option<String>)>>,
}

impl Downloader for PinnedControlStub {
    fn endpoint(&self) -> Option<String> {
        Some("transmission|stub".into())
    }
    fn query_task_status(
        &self,
        _: &str,
        _: &str,
    ) -> Result<downloader::ClientTaskQuery, DownloaderError> {
        Ok(self.query.clone())
    }
    fn pause_task(&self, info_hash: &str) -> Result<(), DownloaderError> {
        self.paused_by_hash.lock().push(info_hash.into());
        Ok(())
    }
    fn pause_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
    ) -> Result<(), DownloaderError> {
        self.paused_by_instance.lock().push((
            info_hash.into(),
            task_instance_id.into(),
            session_id.map(str::to_string),
        ));
        Ok(())
    }
    fn submit_verified(
        &self,
        _: &SubmitPayload,
        _: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        unreachable!()
    }
    fn completed_files(&self, _: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        unreachable!()
    }
}

#[test]
fn round2_control_uses_instance_pinned_rpc_when_task_instance_id_present() {
    let hash = "5656565656565656565656565656565656565656";
    let stub = Arc::new(PinnedControlStub {
        query: downloader::ClientTaskQuery {
            exists: true,
            info_hash: Some(hash.into()),
            owned_by_tag: true,
            task_instance_id: Some("77".into()),
            session_id: Some("sess-ctrl".into()),
            ..Default::default()
        },
        paused_by_hash: parking_lot::Mutex::new(vec![]),
        paused_by_instance: parking_lot::Mutex::new(vec![]),
    });
    let (_dir, state) = make_state(stub.clone());
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-ctrl-pin",
        "cm-op:ctrl-pin",
        hash,
        BoostTaskState::Seeding,
        Some("transmission|stub"),
        Some("sess-ctrl"),
        Some("77"),
    );
    let raw = serde_json::to_vec(&json!({
        "task_fact_id": "tf-ctrl-pin",
        "action": "pause"
    }))
    .unwrap();
    let targets = [store::plugins::PluginGrantScope::Global];
    let cause = store::plugins::PluginCommandCause::root("test");
    let subject = store::plugins::PluginSubject::Task {
        plugin_id: "cm.boost".into(),
        task_id: "t1".into(),
    };
    let ctx = PluginEffectContext {
        operation_id: domain::PluginOperationId::new(),
        plugin_id: Some("cm.boost"),
        kind: "downloader.control",
        attempt: 1,
        generation: Some(1),
        subject: &subject,
        canonical_method: "GUEST-CMD",
        targets: &targets,
        cause: &cause,
        payload: Some(&raw),
        now: 250,
    };
    let step = execute_downloader_command_step(&state, &ctx);
    assert!(
        matches!(step, ExternalEffectStep::Succeeded { .. }),
        "{step:?}"
    );
    assert!(stub.paused_by_hash.lock().is_empty());
    assert_eq!(
        stub.paused_by_instance.lock().as_slice(),
        &[(
            hash.to_string(),
            "77".to_string(),
            Some("sess-ctrl".to_string())
        )]
    );
    let _ = parse_delete_intent(
        &state
            .store
            .get_boost_task_fact("tf-ctrl-pin")
            .unwrap()
            .unwrap(),
    );
}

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
    let step = execute_prepare_cleanup(&state, "cm.boost", &targets, &prep, 200);
    assert!(
        matches!(step, ExternalEffectStep::Rejected { ref phase } if phase == "file-identity-mismatch"),
        "incomplete host_evidence must still reject bystander file at unverifiable path, got {step:?}"
    );
    assert_eq!(std::fs::read(&file_b).unwrap(), b"bystander-file-b");
}
