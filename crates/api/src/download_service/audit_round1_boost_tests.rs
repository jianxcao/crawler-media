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

use super::audit_round1_tests::{make_state, seed_boost_task_and_owner, seed_downloader_row};
use super::task_delete_boost::build_delete_manifest;
use crate::plugins::boost::config::BoostConfig;
use crate::plugins::boost::cycle_submit::check_boost_payload_guards;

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
    let res = check_boost_payload_guards(
        &state,
        dl.as_ref(),
        Some(1024),
        "cm.boost",
        dl_id,
        "op-1",
        1024,
        0,
        0,
        Some("/other-volume/boost"),
        Some("boost"),
    );
    assert_eq!(
        res.map(|(code, _)| code),
        Some("insufficient_disk_space"),
        "override volume with 100B free must reject 1024B torrent"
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
