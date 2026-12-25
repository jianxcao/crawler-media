use std::path::PathBuf;
use std::sync::atomic::Ordering;

use api::ApiState;
use serde_json::Value;
use store::Store;

use super::super::support::base_support::plugin_http_support::{TOKEN, req_json};
use super::*;

pub(super) async fn submit_cmd(
    env: &BrushEnv,
    key: &str,
    body: Value,
) -> (uuid::Uuid, domain::PluginOperationId) {
    let rev = env
        .http
        .state
        .store()
        .get_plugin(BRUSH_PLUGIN_ID)
        .unwrap()
        .unwrap()
        .revision;
    let (st, _, resp) = env
        .http
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{BRUSH_PLUGIN_ID}/commands"),
            Some(TOKEN),
            &[
                ("If-Match", &format!("\"{rev}\"")),
                ("Idempotency-Key", key),
            ],
            Some(body),
        ))
        .await;
    assert_eq!(st, 202, "{resp}");
    let id: uuid::Uuid = resp["data"]["operation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    (id, domain::PluginOperationId::from_uuid(id))
}

pub(super) fn open_fail_retained_trigger(store: &Store) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_retained BEFORE UPDATE OF state ON boost_task_facts
        WHEN NEW.state='retained_only' BEGIN SELECT RAISE(ABORT,'fixture: write unavailable'); END;",
    )
    .unwrap();
    db
}

pub(super) fn seed_original_seeding(
    env: &BrushEnv,
    tag: &str,
    now: i64,
) -> (String, String, PathBuf) {
    let (tid, hash) = seed_task_with_live(
        env,
        env.site_search,
        tag,
        "Original",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 1,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let file = env.stage_dir().join("Original.mkv");
    std::fs::write(&file, [5; 4096]).unwrap();
    env.dl.set_task_files(&hash, vec![file.clone()], 4096);
    (tid, hash, file)
}

pub(super) fn seed_hold_downloading(
    env: &BrushEnv,
    tag: &str,
    now: i64,
) -> (String, String, PathBuf) {
    let (tid, hash) = seed_task_with_live(
        env,
        env.site_search,
        tag,
        "Original",
        4096,
        BoostTaskState::Downloading,
        Some(false),
        Some(now + 7 * 86400),
        Some(now + 60),
        BoostProtectionState::Protected,
        Some("hold-active"),
        MemoryTaskMetrics {
            progress: 0.4,
            upload_speed: 1,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let file = env.stage_dir().join("Original.mkv");
    std::fs::write(&file, [5; 4096]).unwrap();
    env.dl.set_task_files(&hash, vec![file.clone()], 4096);
    (tid, hash, file)
}

pub(super) fn reconcile_round(state: &ApiState, op: domain::PluginOperationId) {
    api::recover_plugin_startup_for_test(state).unwrap();
    api::reconcile_plugin_pending_for_test(state).unwrap();
    let _ = api::run_plugin_reconcile_for_test(state, op);
}

#[tokio::test]
async fn review_1d_direct_delete() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(
                env.site_search,
                &env.srv.url("new.torrent"),
                "New.S01E02",
            )],
            ..Default::default()
        },
    );
    let (tid, hash, file) = seed_original_seeding(&env, "auto-cleanup", now);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "dynamic_delete":true,
            "dry_run":false,
        }),
    );
    let db = open_fail_retained_trigger(&store);
    let (id, op) = submit_cmd(
        &env,
        "r9cc-rpc",
        json!({"kind":"downloader.delete-task","payload":{"task_id":tid}}),
    )
    .await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    let result = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert!(
        env.dl.task_files_by_hash(&hash).unwrap().is_none(),
        "{result:?}"
    );
    db.execute_batch("DROP TRIGGER fail_retained").unwrap();

    reconcile_round(&env.http.state, op);
    let first_rev = store.get_boost_task_fact(&tid).unwrap().unwrap().revision;
    reconcile_round(&env.http.state, op);

    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    let tf = store.get_boost_task_fact(&tid).unwrap().unwrap();
    assert!(after.state.is_terminal(), "{after:?} task={:?}", tf.state);
    assert_eq!(tf.state, BoostTaskState::RetainedOnly);
    assert_eq!(tf.retained_bytes, 4096);
    assert_eq!(
        tf.revision, first_rev,
        "second reconcile must not bump revision"
    );
    assert_eq!(std::fs::read(&file).unwrap(), vec![5; 4096]);
}

#[tokio::test]
async fn review_1d_replaced_instance() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, _file) = seed_original_seeding(&env, "auto-cleanup-rep", now);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "dynamic_delete":true,
            "dry_run":false,
        }),
    );
    let db = open_fail_retained_trigger(&store);
    let (id, op) = submit_cmd(
        &env,
        "r1d-rep",
        json!({"kind":"downloader.delete-task","payload":{"task_id":tid}}),
    )
    .await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    assert!(env.dl.task_files_by_hash(&hash).unwrap().is_none());
    db.execute_batch("DROP TRIGGER fail_retained").unwrap();

    env.dl
        .inner
        .submit_verified(
            &downloader::SubmitPayload::Magnet {
                uri: format!("magnet:?xt=urn:btih:{hash}"),
                info_hash: hash.clone(),
            },
            &downloader::SubmitOptions {
                ownership_tag: "other-owner".into(),
                existing_owned_tags: vec![],
                save_path: None,
                category: None,
                extra_tags: vec![],
                paused: false,
                upload_limit: None,
                download_limit: None,
                sequential: false,
                first_last_piece: false,
            },
        )
        .unwrap();
    reconcile_round(&env.http.state, op);
    let operation = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    let replacement_live = env
        .dl
        .inner
        .task_snapshots()
        .unwrap()
        .iter()
        .any(|s| s.info_hash.eq_ignore_ascii_case(&hash));
    assert!(
        replacement_live && !operation.state.is_terminal(),
        "replacement_live={replacement_live} op={operation:?}"
    );
    assert_eq!(
        store.get_boost_task_fact(&tid).unwrap().unwrap().state,
        BoostTaskState::Seeding
    );
}

#[tokio::test]
async fn review_1d_rpc_response_lost() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(
                env.site_search,
                &env.srv.url("new.torrent"),
                "New.S01E02",
            )],
            ..Default::default()
        },
    );
    let (tid, hash, file) = seed_original_seeding(&env, "auto-cleanup", now);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "dynamic_delete":true,
            "dry_run":false,
        }),
    );
    env.dl.lose_delete_response.store(true, Ordering::SeqCst);
    let (id, op) = submit_cmd(&env, "r9cc-rpc", json!({"kind":"boost.run","payload":{}})).await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    let result = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert!(
        env.dl.task_files_by_hash(&hash).unwrap().is_none(),
        "{result:?}"
    );
    reconcile_round(&env.http.state, op);
    let after = store.get_plugin_operation_admin(id).unwrap().unwrap();
    let tf = store.get_boost_task_fact(&tid).unwrap().unwrap();
    assert_eq!(tf.state, BoostTaskState::RetainedOnly, "after={after:?}");
    assert_eq!(tf.retained_bytes, 4096);
    assert_eq!(std::fs::read(&file).unwrap(), vec![5; 4096]);
    assert_ne!(
        after.operation.state,
        store::plugins::PluginOperationState::Succeeded,
        "stale evicted_tasks=0 success summary must not be published: {after:?}"
    );
}

#[tokio::test]
async fn review_1d_lost_offline() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, file) = seed_original_seeding(&env, "auto-cleanup-off", now);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "dynamic_delete":true,
            "dry_run":false,
        }),
    );
    env.dl.lose_delete_response.store(true, Ordering::SeqCst);
    env.dl.fail_snapshots.store(true, Ordering::SeqCst);
    let (id, op) = submit_cmd(
        &env,
        "r1d-off",
        json!({"kind":"downloader.delete-task","payload":{"task_id":tid}}),
    )
    .await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    assert!(env.dl.task_files_by_hash(&hash).unwrap().is_none());

    reconcile_round(&env.http.state, op);
    let after = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(!after.state.is_terminal(), "{after:?}");

    env.dl.fail_snapshots.store(false, Ordering::SeqCst);
    reconcile_round(&env.http.state, op);
    let tf = store.get_boost_task_fact(&tid).unwrap().unwrap();
    assert_eq!(tf.state, BoostTaskState::RetainedOnly);
    assert_eq!(tf.retained_bytes, 4096);
    assert_eq!(std::fs::read(&file).unwrap(), vec![5; 4096]);
}

#[tokio::test]
async fn review_1d_hold() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![make_torrent(
                env.site_search,
                &env.srv.url("new.torrent"),
                "New.S01E02",
            )],
            ..Default::default()
        },
    );
    let (tid, hash, _file) = seed_hold_downloading(&env, "auto-cleanup", now);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "delete_on_free_expired":true, "auto_cleanup_files":false, "dynamic_delete":false,
            "dry_run":false,
        }),
    );
    let db = open_fail_retained_trigger(&store);
    let (id, op) = submit_cmd(&env, "r9cc-rpc", json!({"kind":"boost.run","payload":{}})).await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    let result = store.get_plugin_operation_admin(id).unwrap().unwrap();
    assert!(
        env.dl.task_files_by_hash(&hash).unwrap().is_none(),
        "{result:?}"
    );
    db.execute_batch("DROP TRIGGER fail_retained").unwrap();

    reconcile_round(&env.http.state, op);
    let tf = store.get_boost_task_fact(&tid).unwrap().unwrap();
    assert_eq!(tf.state, BoostTaskState::RetainedOnly);
    assert_eq!(
        (tf.hold_until, tf.protection_state),
        (None, BoostProtectionState::Eligible)
    );
}

#[tokio::test]
async fn review_1d_hold_changed() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let (tid, hash, _file) = seed_hold_downloading(&env, "auto-cleanup-hc", now);
    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites":[env.site_search.to_string()],
            "downloader_id":env.dl_id,
            "budget_bytes":4096,
            "watermark_low_bytes":0,
            "delete_on_free_expired":true, "auto_cleanup_files":false, "dynamic_delete":false,
            "dry_run":false,
        }),
    );
    let db = open_fail_retained_trigger(&store);
    let (_id, op) = submit_cmd(&env, "r1d-hc", json!({"kind":"boost.run","payload":{}})).await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    assert!(env.dl.task_files_by_hash(&hash).unwrap().is_none());
    db.execute_batch("DROP TRIGGER fail_retained").unwrap();

    let staged = store.get_boost_task_fact(&tid).unwrap().unwrap();
    let changed = store
        .upsert_boost_task_fact(&store::UpsertBoostTaskFactInput {
            task_fact_id: staged.task_fact_id.clone(),
            plugin_id: staged.plugin_id.clone(),
            quota_key: staged.quota_key.clone(),
            downloader_id: staged.downloader_id,
            ownership_tag: staged.ownership_tag.clone(),
            info_hash: staged.info_hash.clone(),
            site_id: staged.site_id,
            state: staged.state,
            occupied_bytes: staged.occupied_bytes,
            retained_bytes: staged.retained_bytes,
            hr_active: staged.hr_active,
            hr_until: staged.hr_until,
            hold_until: staged.hold_until,
            free_until: staged.free_until,
            protection_state: BoostProtectionState::Protected,
            protection_reason: Some("admin-pinned".into()),
            observed_at: now,
            expected_revision: Some(staged.revision),
            now_utc: now,
        })
        .unwrap();

    reconcile_round(&env.http.state, op);
    let after = store.get_boost_task_fact(&tid).unwrap().unwrap();
    assert_eq!(after.state, BoostTaskState::RetainedOnly);
    assert_eq!(after.protection_state, BoostProtectionState::Protected);
    assert_eq!(after.protection_reason, changed.protection_reason);
    assert_eq!(after.hold_until, changed.hold_until);
}

#[tokio::test]
async fn review_1d_stop() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let now = api::job_loop::unix_now();
    let cand = make_torrent(
        env.site_search,
        &env.srv.url("new-evict.torrent"),
        "EvictReplacement.S01E01",
    );
    env.search_provider.feeds.lock().unwrap().insert(
        env.site_search,
        SiteFeedData {
            search_hits: vec![cand],
            ..Default::default()
        },
    );

    let (_tid_slow_new, h_slow_new) = seed_task_with_live(
        &env,
        env.site_search,
        "ev-slow-new",
        "SlowNew",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 10,
            added_at: Some(now - 100),
            ..Default::default()
        },
    );
    let (_tid_slow_old, h_slow_old) = seed_task_with_live(
        &env,
        env.site_search,
        "ev-slow-old",
        "SlowOld",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        Some(now - 60),
        None,
        BoostProtectionState::Protected,
        Some("hold-active"),
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 10,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let stage = env.stage_dir();
    let f_new = stage.join("SlowNew.mkv");
    let f_old = stage.join("SlowOld.mkv");
    std::fs::write(&f_new, vec![1u8; 4096]).unwrap();
    std::fs::write(&f_old, vec![2u8; 4096]).unwrap();
    env.dl
        .set_task_files(&h_slow_new, vec![f_new.clone()], 4096);
    env.dl
        .set_task_files(&h_slow_old, vec![f_old.clone()], 4096);

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "budget_bytes": 8192,
            "watermark_low_bytes": 4096,
            "dynamic_delete": true,
            "dry_run": false,
        }),
    );
    let _db = open_fail_retained_trigger(&store);
    let (_id, op) = submit_cmd(&env, "r9cc-rpc", json!({"kind":"boost.run","payload":{}})).await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    assert!(env.dl.task_files_by_hash(&h_slow_old).unwrap().is_none());
    assert!(f_old.exists() && f_new.exists());
    assert!(env.dl.task_files_by_hash(&h_slow_new).unwrap().is_some());
}

#[tokio::test]
async fn review_1d_skip_protected() {
    let env = BrushEnv::new(4096);
    let now = api::job_loop::unix_now();
    let (_tid_protected, h_protected) = seed_task_with_live(
        &env,
        env.site_search,
        "ev-protected-old",
        "ProtectedOld",
        4096,
        BoostTaskState::Seeding,
        Some(true),
        Some(now + 3600),
        None,
        BoostProtectionState::Protected,
        Some("hr-active"),
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 1,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let (_tid_eligible, h_eligible) = seed_task_with_live(
        &env,
        env.site_search,
        "ev-eligible-new",
        "EligibleNew",
        4096,
        BoostTaskState::Seeding,
        Some(false),
        None,
        None,
        BoostProtectionState::Eligible,
        None,
        MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: 10,
            added_at: Some(now - 100),
            ..Default::default()
        },
    );
    let stage = env.stage_dir();
    let f_prot = stage.join("ProtectedOld.mkv");
    let f_elig = stage.join("EligibleNew.mkv");
    std::fs::write(&f_prot, vec![1u8; 4096]).unwrap();
    std::fs::write(&f_elig, vec![2u8; 4096]).unwrap();
    env.dl.set_task_files(&h_protected, vec![f_prot], 4096);
    env.dl.set_task_files(&h_eligible, vec![f_elig], 4096);

    save_plugin_cfg(
        &env.http.state,
        BRUSH_PLUGIN_ID,
        json!({
            "sites": [env.site_search.to_string()],
            "downloader_id": env.dl_id.to_string(),
            "budget_bytes": 8192,
            "watermark_low_bytes": 4096,
            "dynamic_delete": true,
            "auto_cleanup_files": false,
            "dry_run": false,
        }),
    );
    let (_id, op) = submit_cmd(
        &env,
        "r1d-skip-prot",
        json!({"kind":"boost.run","payload":{}}),
    )
    .await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    let protected_live = env.dl.task_files_by_hash(&h_protected).unwrap().is_some();
    let eligible_live = env.dl.task_files_by_hash(&h_eligible).unwrap().is_some();
    assert!(
        protected_live && !eligible_live,
        "protected_live={protected_live} eligible_live={eligible_live}"
    );
}

#[path = "review_b0_delete.rs"]
mod review_b0_delete;

#[path = "review_b0_session.rs"]
mod review_b0_session;
