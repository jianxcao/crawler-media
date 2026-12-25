use std::path::{Path, PathBuf};
use std::sync::Arc;

use domain::{DownloaderId, PluginOperationId, SiteId, Torrent};
use downloader::{
    ClientSubmitResult, ClientTaskQuery, Downloader, DownloaderError, PathMap, SubmitOptions,
    SubmitPayload, TaskFileEntry, TaskFileSet,
};
use parking_lot::Mutex;
use serde_json::json;
use store::download_operations::{
    AcceptDownloadOperationInput, BoostProtectionState, BoostTaskState, DownloadOwnershipState,
    DownloadProvenanceKind, RecordDownloadOwnershipInput, UpsertBoostTaskFactInput,
};
use store::plugins::{
    PluginCommandCause, PluginGrantScope, PluginLifecycleObservation, PluginSubject,
    PluginVersionMetadata,
};
use store::{DownloaderRow, Store};

use super::plugin_command_cleanup::{execute_delete_files, execute_prepare_cleanup};
use super::plugin_command_ops::{
    execute_delete_task, execute_downloader_command_step, find_task_for_plugin,
    normalize_task_file_path,
};
use super::task_delete_boost::parse_delete_intent;
use crate::management::ApiState;
use crate::plugins::{ExternalEffectStep, PluginEffectContext};

struct NoopFetcher;

impl indexer::Fetcher for NoopFetcher {
    fn fetch(&self, _req: &indexer::FetchRequest) -> Result<String, indexer::IndexerError> {
        Err(indexer::IndexerError::Fetch("noop".into()))
    }
}

pub(super) fn make_state(dl: Arc<dyn Downloader>) -> (tempfile::TempDir, ApiState) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
    let state = ApiState::new_arc_with_admin_password(
        store,
        "test-token".into(),
        Some("test-pass".into()),
        indexer::RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoopFetcher),
        dl,
    )
    .unwrap();
    (dir, state)
}

pub(super) fn seed_plugin(store: &Store, plugin_id: &str) -> i64 {
    let rec = store
        .register_plugin_version(
            &PluginVersionMetadata {
                plugin_id: plugin_id.into(),
                package_hash: "abc123".into(),
                version: "1.0.0".into(),
                manifest_json: "{}".into(),
                config_schema_json: "{}".into(),
                state_schema: "1".into(),
                artifact_path: "/tmp/test.cmplugin".into(),
                package_source: "local".into(),
                ui_metadata_ref: None,
                credential_bound: false,
            },
            0,
        )
        .unwrap();
    let op = uuid::Uuid::new_v4();
    let enabling = store
        .begin_plugin_lifecycle(plugin_id, rec.revision, op, true)
        .unwrap();
    let enabled = store
        .finalize_plugin_lifecycle(&PluginLifecycleObservation {
            plugin_id: plugin_id.into(),
            operation_id: op,
            revision: enabling.revision,
            generation: enabling.generation,
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: true,
        })
        .unwrap();
    enabled.generation
}

pub(super) fn seed_downloader_row(store: &Store, dl_id: DownloaderId, maps: Vec<PathMap>) {
    store
        .insert_downloader(&DownloaderRow {
            id: dl_id,
            name: "dl-test".into(),
            kind: "qbittorrent".into(),
            url: "http://127.0.0.1:1".into(),
            username: None,
            password: None,
            api_key: None,
            category: None,
            path_maps: maps,
            is_default: true,
            enabled: true,
        })
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
pub(super) fn seed_boost_task_and_owner(
    store: &Store,
    plugin_id: &str,
    dl_id: DownloaderId,
    task_fact_id: &str,
    tag: &str,
    hash: &str,
    state: BoostTaskState,
    endpoint: Option<&str>,
    session_id: Option<&str>,
    instance_id: Option<&str>,
) {
    let op_id = format!("op-{task_fact_id}");
    let site_id = SiteId::new();
    let enclosure = format!("https://example.invalid/{hash}.torrent");
    store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: op_id.clone(),
            idempotency_key: format!("ik-{task_fact_id}"),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some(plugin_id.into()),
            subject: plugin_id.into(),
            cause_id: "seed".into(),
            site_id: Some(site_id),
            downloader_id: Some(dl_id),
            endpoint_fingerprint: endpoint.map(str::to_string),
            enclosure: enclosure.clone(),
            ownership_tag: tag.into(),
            info_hash: Some(hash.into()),
            bytes_digest: Some(format!("dig-{task_fact_id}")),
            verified_bytes: Some(1024),
            request_digest: format!("req-{task_fact_id}"),
            now_utc: 100,
        })
        .unwrap();
    store
        .record_download_ownership(&RecordDownloadOwnershipInput {
            downloader_id: dl_id,
            ownership_tag: tag.into(),
            info_hash: Some(hash.into()),
            operation_id: op_id,
            subscribe_id: None,
            plugin_id: Some(plugin_id.into()),
            subject: plugin_id.into(),
            site_id: Some(site_id),
            enclosure,
            ownership_state: DownloadOwnershipState::Owned,
            provenance_kind: DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(1024),
            bytes_digest: None,
            endpoint_fingerprint: endpoint.map(str::to_string),
            session_id: session_id.map(str::to_string),
            task_instance_id: instance_id.map(str::to_string),
            fresh_creation_proof: None,
            now_utc: 100,
        })
        .unwrap();
    store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: task_fact_id.into(),
            plugin_id: plugin_id.into(),
            quota_key: format!("{plugin_id}:{dl_id}"),
            downloader_id: dl_id,
            ownership_tag: tag.into(),
            info_hash: hash.into(),
            site_id: None,
            state,
            occupied_bytes: if state == BoostTaskState::RetainedOnly {
                0
            } else {
                1024
            },
            retained_bytes: if state == BoostTaskState::RetainedOnly {
                1024
            } else {
                0
            },
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: 100,
            expected_revision: None,
            now_utc: 100,
        })
        .unwrap();
}

#[test]
fn normalize_task_file_path_never_double_remaps_already_absolute_paths() {
    let chained = vec![PathMap::new("/A", "/B"), PathMap::new("/B", "/C")];
    assert_eq!(
        normalize_task_file_path("/A", Path::new("/B/episode.mkv"), &chained),
        "/B/episode.mkv"
    );

    let nested = vec![PathMap::new("/downloads", "/downloads/qb")];
    assert_eq!(
        normalize_task_file_path("/downloads", Path::new("/downloads/qb/movie.mkv"), &nested),
        "/downloads/qb/movie.mkv"
    );
}

#[test]
fn find_task_for_plugin_falls_through_when_same_hash_exists_on_multiple_downloaders() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let dl_a = DownloaderId::new();
    let dl_b = DownloaderId::new();
    let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    seed_boost_task_and_owner(
        &store,
        "cm.boost",
        dl_a,
        "tf-a",
        "cm-op:a",
        hash,
        BoostTaskState::Seeding,
        None,
        None,
        None,
    );
    seed_boost_task_and_owner(
        &store,
        "cm.boost",
        dl_b,
        "tf-b",
        "cm-op:b",
        hash,
        BoostTaskState::Seeding,
        None,
        None,
        None,
    );
    let found_a = find_task_for_plugin(&store, "cm.boost", Some(hash), Some(dl_a))
        .unwrap()
        .expect("dl_a task");
    let found_b = find_task_for_plugin(&store, "cm.boost", Some(hash), Some(dl_b))
        .unwrap()
        .expect("dl_b task");
    assert_eq!(found_a.task_fact_id, "tf-a");
    assert_eq!(found_b.task_fact_id, "tf-b");
}

#[test]
fn control_rejects_non_active_retained_only_task() {
    let dl = Arc::new(downloader::MemoryDownloader::new("/tmp"));
    let (_dir, state) = make_state(dl);
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-ret",
        "cm-op:ret",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        BoostTaskState::RetainedOnly,
        Some("memory|memory"),
        None,
        None,
    );
    let raw = serde_json::to_vec(&json!({
        "task_fact_id": "tf-ret",
        "action": "pause"
    }))
    .unwrap();
    let targets = [PluginGrantScope::Global];
    let cause = PluginCommandCause::root("test");
    let subject = PluginSubject::Task {
        plugin_id: "cm.boost".into(),
        task_id: "t1".into(),
    };
    let ctx = PluginEffectContext {
        operation_id: PluginOperationId::new(),
        plugin_id: Some("cm.boost"),
        kind: "downloader.control",
        attempt: 1,
        generation: Some(1),
        subject: &subject,
        canonical_method: "GUEST-CMD",
        targets: &targets,
        cause: &cause,
        payload: Some(&raw),
        now: 200,
    };
    let step = execute_downloader_command_step(&state, &ctx, None);
    assert!(
        matches!(step, ExternalEffectStep::Rejected { ref phase } if phase == "invalid-task-state"),
        "expected invalid-task-state, got {step:?}"
    );
}

struct LabellessStubDownloader {
    endpoint: String,
    query: ClientTaskQuery,
    files: Option<TaskFileSet>,
    fail_delete: bool,
    deleted_by_hash: Mutex<Vec<String>>,
    deleted_by_instance: Mutex<Vec<(String, String, Option<String>)>>,
}

impl Downloader for LabellessStubDownloader {
    fn supports_labels(&self) -> bool {
        false
    }

    fn endpoint(&self) -> Option<String> {
        Some(self.endpoint.clone())
    }

    fn query_task_status(&self, _: &str, _: &str) -> Result<ClientTaskQuery, DownloaderError> {
        Ok(self.query.clone())
    }

    fn task_files_by_hash(&self, _: &str) -> Result<Option<TaskFileSet>, DownloaderError> {
        Ok(self.files.clone())
    }

    fn task_files_by_instance(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> Result<Option<TaskFileSet>, DownloaderError> {
        Ok(self.files.clone())
    }

    fn delete_task(&self, info_hash: &str, _: bool) -> Result<(), DownloaderError> {
        self.deleted_by_hash.lock().push(info_hash.into());
        if self.fail_delete {
            return Err(DownloaderError::Message("simulated rpc fail".into()));
        }
        Ok(())
    }

    fn delete_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        _: bool,
    ) -> Result<(), DownloaderError> {
        self.deleted_by_instance.lock().push((
            info_hash.into(),
            task_instance_id.into(),
            session_id.map(str::to_string),
        ));
        if self.fail_delete {
            return Err(DownloaderError::Message("simulated rpc fail".into()));
        }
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
fn labelless_delete_rejects_mismatched_instance_and_stages_intent_before_pinned_delete() {
    let hash = "cccccccccccccccccccccccccccccccccccccccc";
    let wrong_client = Arc::new(LabellessStubDownloader {
        endpoint: "transmission|stub".into(),
        query: ClientTaskQuery {
            exists: true,
            info_hash: Some(hash.into()),
            owned_by_tag: false,
            task_instance_id: Some("999".into()),
            session_id: Some("sess-1".into()),
            ..Default::default()
        },
        files: Some(TaskFileSet {
            save_path: "/downloads".into(),
            files: vec![TaskFileEntry {
                path: PathBuf::from("ep.mkv"),
                length: 4,
                complete: true,
            }],
            total_bytes: 4,
            claimed_by_app: false,
            tags: vec![],
            category: None,
        }),
        fail_delete: false,
        deleted_by_hash: Mutex::new(vec![]),
        deleted_by_instance: Mutex::new(vec![]),
    });
    let (_dir, state) = make_state(wrong_client.clone());
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-labelless",
        "cm-op:labelless",
        hash,
        BoostTaskState::Seeding,
        Some("transmission|stub"),
        Some("sess-1"),
        Some("42"),
    );
    let raw = serde_json::to_vec(&json!({ "task_id": "tf-labelless" })).unwrap();
    let targets = [PluginGrantScope::Global];
    let step = execute_delete_task(&state, "cm.boost", &targets, &raw, 200);
    assert!(
        matches!(step, ExternalEffectStep::Rejected { ref phase } if phase == "downloader-task-foreign"),
        "labelless instance mismatch must reject, got {step:?}"
    );
    assert!(wrong_client.deleted_by_hash.lock().is_empty());
    assert!(wrong_client.deleted_by_instance.lock().is_empty());

    // Now test matching instance with failing RPC delete: intent MUST be staged before RPC
    // and delete MUST call instance-pinned delete_task_instance!
    let matching_client = Arc::new(LabellessStubDownloader {
        endpoint: "transmission|stub".into(),
        query: ClientTaskQuery {
            exists: true,
            info_hash: Some(hash.into()),
            owned_by_tag: false,
            task_instance_id: Some("42".into()),
            session_id: Some("sess-1".into()),
            ..Default::default()
        },
        files: Some(TaskFileSet {
            save_path: "/downloads".into(),
            files: vec![TaskFileEntry {
                path: PathBuf::from("ep.mkv"),
                length: 4,
                complete: true,
            }],
            total_bytes: 4,
            claimed_by_app: false,
            tags: vec![],
            category: None,
        }),
        fail_delete: true,
        deleted_by_hash: Mutex::new(vec![]),
        deleted_by_instance: Mutex::new(vec![]),
    });
    let (_dir2, state2) = make_state(matching_client.clone());
    seed_boost_task_and_owner(
        &state2.store,
        "cm.boost",
        dl_id,
        "tf-labelless-ok",
        "cm-op:labelless-ok",
        hash,
        BoostTaskState::Seeding,
        Some("transmission|stub"),
        Some("sess-1"),
        Some("42"),
    );
    let raw2 = serde_json::to_vec(&json!({ "task_id": "tf-labelless-ok" })).unwrap();
    let step2 = execute_delete_task(&state2, "cm.boost", &targets, &raw2, 200);
    assert!(matches!(step2, ExternalEffectStep::Unknown { .. }));
    assert!(
        matching_client.deleted_by_hash.lock().is_empty(),
        "must not fall back to hash-only delete_task"
    );
    assert_eq!(
        matching_client.deleted_by_instance.lock().as_slice(),
        &[(
            hash.to_string(),
            "42".to_string(),
            Some("sess-1".to_string())
        )]
    );
    let staged = state2
        .store
        .get_boost_task_fact("tf-labelless-ok")
        .unwrap()
        .unwrap();
    let (_, intent) =
        parse_delete_intent(&staged).expect("delete_intent must be staged before RPC");
    assert_eq!(intent.status, "pending");
    assert!(!intent.delete_files);
}

pub(super) fn retained_json(store: &Store, task_id: &str, root: &Path, files: &[&Path]) -> String {
    let tf = store.get_boost_task_fact(task_id).unwrap().unwrap();
    let fset = TaskFileSet {
        save_path: root.to_str().unwrap().into(),
        files: files
            .iter()
            .map(|p| TaskFileEntry {
                path: p.to_path_buf(),
                length: p.metadata().unwrap().len(),
                complete: true,
            })
            .collect(),
        total_bytes: 1024,
        claimed_by_app: false,
        tags: vec![tf.ownership_tag.clone()],
        category: None,
    };
    let manifest = super::task_delete_boost::build_delete_manifest(
        &fset,
        &[PathMap::new(root.to_str().unwrap(), root)],
    );
    assert!(manifest.evidence.manifest_complete);
    json!({
        "save_path": manifest.save_path, "allowed_roots":manifest.allowed_roots,
        "paths":manifest.paths, "delete_intent":{
            "status":"completed","delete_files":false,"expected_retained_bytes":tf.occupied_bytes,
            "ownership_tag":tf.ownership_tag,"info_hash":tf.info_hash,"host_evidence":manifest.evidence,
        }
    }).to_string()
}

#[test]
fn prepare_cleanup_and_delete_files_reject_replaced_file_identity_toctou() {
    let stage_dir = tempfile::tempdir_in("/tmp").unwrap();
    let dl = Arc::new(downloader::MemoryDownloader::new(stage_dir.path()));
    let (_dir, state) = make_state(dl);
    let plugin_gen = seed_plugin(&state.store, "cm.boost");
    let dl_id = DownloaderId::from_uuid(uuid::Uuid::nil());
    let victim = stage_dir.path().join("victim.mkv");
    std::fs::write(&victim, b"original-boost-payload").unwrap();

    seed_boost_task_and_owner(
        &state.store,
        "cm.boost",
        dl_id,
        "tf-toctou",
        "cm-op:toctou",
        "dddddddddddddddddddddddddddddddddddddddd",
        BoostTaskState::Seeding,
        Some("memory|memory"),
        None,
        None,
    );
    let paths_json = retained_json(&state.store, "tf-toctou", stage_dir.path(), &[&victim]);
    let ret = state
        .store
        .mark_boost_task_retained_with_paths("tf-toctou", 1, 1024, Some(&paths_json), 150)
        .unwrap();

    let targets = [PluginGrantScope::Global];
    let prep_raw = serde_json::to_vec(&json!({
        "targets": [{ "task_id": "tf-toctou", "expected_revision": ret.revision }],
        "reason": "test-toctou",
    }))
    .unwrap();
    let prep_step = execute_prepare_cleanup(
        &state,
        None,
        "cm.boost",
        &targets,
        &prep_raw,
        200,
        store::download_operations::CleanupAdmission::ManualPreview,
    );
    let ExternalEffectStep::Succeeded {
        result: Some(prep_bytes),
    } = prep_step
    else {
        panic!("prepare cleanup failed: {prep_step:?}");
    };
    let prep_val: serde_json::Value = serde_json::from_slice(&prep_bytes).unwrap();
    let plan_handle = prep_val["plan_handle"].as_str().unwrap().to_string();
    let plan_rev = prep_val["revision"].as_i64().unwrap();

    // Replace the file with a different file (different size/inode) between prepare and delete!
    std::fs::remove_file(&victim).unwrap();
    std::fs::write(&victim, b"precious-user-replacement-file").unwrap();

    let del_raw = serde_json::to_vec(&json!({
        "host_file_plan_handle": plan_handle,
        "revision": plan_rev,
    }))
    .unwrap();
    let cause = PluginCommandCause::root("test");
    let subject = PluginSubject::Task {
        plugin_id: "cm.boost".into(),
        task_id: "boost.cycle".into(),
    };
    let ctx = PluginEffectContext {
        operation_id: PluginOperationId::new(),
        plugin_id: Some("cm.boost"),
        kind: "downloader.delete-files",
        attempt: 1,
        generation: Some(plugin_gen),
        subject: &subject,
        canonical_method: "GUEST-CMD",
        targets: &targets,
        cause: &cause,
        payload: Some(&del_raw),
        now: 205,
    };
    let del_step = execute_delete_files(&state, &ctx, "cm.boost", &del_raw, None);
    assert!(
        matches!(del_step, ExternalEffectStep::Rejected { ref phase } if phase == "file-identity-mismatch"),
        "replaced file must be rejected, got {del_step:?}"
    );
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        b"precious-user-replacement-file",
        "replacement file must NOT be deleted"
    );
}
