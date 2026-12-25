#[path = "../support/lifecycle.rs"]
mod lifecycle;

use std::sync::{Arc, Mutex};

use lifecycle::{FakeServer, respond};
use plugin_http_support::plugins_fixture::seed_cm_boost_task;
use store::{
    AcceptDownloadOperationInput, BoostProtectionState, BoostTaskState, DownloadOwnershipState,
    DownloadProvenanceKind, RecordDownloadOwnershipInput, UpsertBoostTaskFactInput,
};

use super::*;

struct FakeQbit {
    server: FakeServer,
    deleted: Arc<Mutex<Vec<String>>>,
}

impl FakeQbit {
    fn start(root: &std::path::Path, hash: &str, tag: &str) -> Self {
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let deleted_cl = Arc::clone(&deleted);
        let present = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let present_cl = Arc::clone(&present);
        let info = json!([{
            "hash": hash,
            "tags": tag,
            "name": format!("Task-{tag}"),
            "progress": 1.0,
            "save_path": root,
            "state": "uploading",
            "size": 1024,
        }]);
        let files = json!([{
            "index": 0,
            "name": "movie.mkv",
            "size": 1024,
            "progress": 1.0,
            "priority": 1,
        }]);
        let server = FakeServer::start(move |req, stream| {
            let value = if req.raw.starts_with("POST /api/v2/auth/login") {
                respond(stream, "200 OK", "Set-Cookie: SID=fake; Path=/\r\n", b"Ok.");
                return;
            } else if req.raw.starts_with("GET /api/v2/torrents/info") {
                if present_cl.load(std::sync::atomic::Ordering::SeqCst) {
                    info.clone()
                } else {
                    json!([])
                }
            } else if req.raw.starts_with("GET /api/v2/torrents/files") {
                files.clone()
            } else if req.raw.starts_with("POST /api/v2/torrents/delete") {
                let body = String::from_utf8_lossy(&req.body).to_string();
                deleted_cl.lock().unwrap().push(body);
                present_cl.store(false, std::sync::atomic::Ordering::SeqCst);
                json!({})
            } else {
                respond(stream, "404 Not Found", "", b"not found");
                return;
            };
            respond(stream, "200 OK", "", value.to_string().as_bytes());
        });
        Self { server, deleted }
    }

    fn url(&self) -> String {
        self.server.url()
    }

    fn deleted(&self) -> Vec<String> {
        self.deleted.lock().unwrap().clone()
    }
}

fn insert_qbit_downloader(
    env: &HttpEnv,
    name: &str,
    url: &str,
    root: &std::path::Path,
) -> domain::DownloaderId {
    let id = domain::DownloaderId::new();
    env.state
        .store()
        .insert_downloader(&store::DownloaderRow {
            id,
            name: name.into(),
            kind: "qbittorrent".into(),
            url: url.into(),
            username: Some("admin".into()),
            password: Some("admin".into()),
            api_key: None,
            category: None,
            path_maps: vec![downloader::PathMap::new(
                root.to_string_lossy().as_ref(),
                root.to_path_buf(),
            )],
            is_default: false,
            enabled: true,
        })
        .unwrap();
    id
}

async fn setup_both_authorized(
    env: &HttpEnv,
    a: domain::DownloaderId,
    b: domain::DownloaderId,
) -> (String, Vec<u8>) {
    let pid = "cm.boost";
    let pkg = build_cmd_ui_package(
        pid,
        "1.0.0",
        "bindTest",
        &[
            "read:boost",
            "command:downloader.delete-task",
            "command:downloader.control",
            "command:downloader.prepare-cleanup",
        ],
    );
    env.install_pkg(
        &pkg,
        json!([
            { "capability": "read:boost", "scope": "Global", "sensitive": false },
            { "capability": "command:downloader.delete-task", "scope": { "Object": { "kind": "downloader", "id": a } }, "sensitive": false },
            { "capability": "command:downloader.delete-task", "scope": { "Object": { "kind": "downloader", "id": b } }, "sensitive": false },
            { "capability": "command:downloader.control", "scope": { "Object": { "kind": "downloader", "id": a } }, "sensitive": false },
            { "capability": "command:downloader.control", "scope": { "Object": { "kind": "downloader", "id": b } }, "sensitive": false },
            { "capability": "command:downloader.prepare-cleanup", "scope": { "Object": { "kind": "downloader", "id": a } }, "sensitive": false },
            { "capability": "command:downloader.prepare-cleanup", "scope": { "Object": { "kind": "downloader", "id": b } }, "sensitive": false }
        ]),
    )
    .await;
    env.enable_plugin(pid, env.get_plugin_rev(pid).await, "en-bind")
        .await;
    grant_ui_trust(env, pid).await;
    (pid.to_string(), pkg)
}

async fn resolve_owned(env: &HttpEnv, pid: &str, pkg: &[u8], id: &str) -> serde_json::Value {
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/ui/query"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(pkg)),
                ("x-plugin-generation", "1"),
            ],
            Some(json!({"name":"handles.resolve","input":{"kind":"owned_download","id":id}})),
        ))
        .await;
    assert_ok(st, &body, StatusCode::OK)
}

async fn submit_delete_ui(
    env: &HttpEnv,
    pid: &str,
    pkg: &[u8],
    idem: &str,
    payload: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let (st, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[
                ("x-plugin-package", &sha256_hex(pkg)),
                ("x-plugin-generation", "1"),
                ("idempotency-key", idem),
            ],
            Some(json!({"kind":"downloader.delete-task","payload":payload})),
        ))
        .await;
    (st, body)
}

async fn run_op(env: &HttpEnv, op_id: Uuid) -> serde_json::Value {
    let state = env.state.clone();
    let job = jobs::Job {
        id: domain::JobId::new(),
        def_id: None,
        periodic_task_claim: None,
        kind: jobs::JobKind::PluginCommand,
        scope: jobs::JobScope::PluginOperation(domain::PluginOperationId::from_uuid(op_id)),
        payload: "{}".into(),
        status: jobs::JobStatus::Running,
        attempt: 1,
        run_after: 0,
        started_at: Some(20),
        finished_at: None,
        error: None,
        progress: None,
        concurrency_key: None,
        timeout_secs: Some(60),
    };
    tokio::task::spawn_blocking(move || api::plugins::run_command_job(&state, &job).unwrap())
        .await
        .unwrap();
    let (st, _, body) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugin-operations/{op_id}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_ok(st, &body, StatusCode::OK)
}

#[tokio::test]
async fn both_authorized_resolve_then_insert_b_only_deletes_a() {
    let env = HttpEnv::new().await;
    let hash = "3434343434343434343434343434343434343434";
    let root_a = env._dir.path().join("dl-a");
    let root_b = env._dir.path().join("dl-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let qb_a = FakeQbit::start(&root_a, hash, "z");
    let qb_b = FakeQbit::start(&root_b, hash, "a");
    let a = insert_qbit_downloader(&env, "A", &qb_a.url(), &root_a);
    let b = insert_qbit_downloader(&env, "B", &qb_b.url(), &root_b);
    let site = env.insert_site("BindSite");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();
    seed_cm_boost_task(
        &s,
        a,
        site,
        "z",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );

    let handle = resolve_owned(&env, &pid, &pkg, hash).await;
    seed_cm_boost_task(
        &s,
        b,
        site,
        "a",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );

    let (st, body) = submit_delete_ui(
        &env,
        &pid,
        &pkg,
        "after-resolve",
        json!({"owned_task_handle": handle["handle"], "revision": 1}),
    )
    .await;
    let accepted = assert_ok(st, &body, StatusCode::ACCEPTED);
    let op_id = Uuid::parse_str(accepted["operation_id"].as_str().unwrap()).unwrap();
    let op = run_op(&env, op_id).await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert_eq!(qb_a.deleted().len(), 1);
    assert!(
        qb_b.deleted().is_empty(),
        "B must stay untouched: {:?}",
        qb_b.deleted()
    );
}

#[tokio::test]
async fn both_authorized_enqueue_then_insert_b_only_deletes_a() {
    let env = HttpEnv::new().await;
    let hash = "5656565656565656565656565656565656565656";
    let root_a = env._dir.path().join("dl-a");
    let root_b = env._dir.path().join("dl-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let qb_a = FakeQbit::start(&root_a, hash, "z");
    let qb_b = FakeQbit::start(&root_b, hash, "a");
    let a = insert_qbit_downloader(&env, "A", &qb_a.url(), &root_a);
    let b = insert_qbit_downloader(&env, "B", &qb_b.url(), &root_b);
    let site = env.insert_site("BindSite");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();
    seed_cm_boost_task(
        &s,
        a,
        site,
        "z",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );

    let handle = resolve_owned(&env, &pid, &pkg, hash).await;
    let (st, body) = submit_delete_ui(
        &env,
        &pid,
        &pkg,
        "after-enqueue",
        json!({"owned_task_handle": handle["handle"], "revision": 1}),
    )
    .await;
    let accepted = assert_ok(st, &body, StatusCode::ACCEPTED);
    let op_id = Uuid::parse_str(accepted["operation_id"].as_str().unwrap()).unwrap();

    // Insert B after enqueue, before the command job runs.
    seed_cm_boost_task(
        &s,
        b,
        site,
        "a",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );

    let op = run_op(&env, op_id).await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert_eq!(qb_a.deleted().len(), 1);
    assert!(
        qb_b.deleted().is_empty(),
        "B must stay untouched: {:?}",
        qb_b.deleted()
    );
}

#[tokio::test]
async fn pk_wins_over_colliding_alias_and_stale_or_spoofed_handles_fail_closed() {
    let env = HttpEnv::new().await;
    let hash_a = "7878787878787878787878787878787878787878";
    let hash_b = "9090909090909090909090909090909090909090";
    let root_a = env._dir.path().join("dl-a");
    let root_b = env._dir.path().join("dl-b");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let qb_a = FakeQbit::start(&root_a, hash_a, "pk-tag");
    let qb_b = FakeQbit::start(&root_b, hash_b, "tf-pk-tag");
    let a = insert_qbit_downloader(&env, "A", &qb_a.url(), &root_a);
    let b = insert_qbit_downloader(&env, "B", &qb_b.url(), &root_b);
    let site = env.insert_site("CollisionSite");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();
    let tf_a = seed_cm_boost_task(
        &s,
        a,
        site,
        "pk-tag",
        hash_a,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    assert_eq!(tf_a, "tf-pk-tag");
    // Row B has ownership_tag == "tf-pk-tag" (collides with A's primary key) and newer updated_at!
    seed_cm_boost_task(
        &s,
        b,
        site,
        "tf-pk-tag",
        hash_b,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    s.upsert_boost_task_fact(&UpsertBoostTaskFactInput {
        task_fact_id: "tf-tf-pk-tag".into(),
        plugin_id: pid.clone(),
        quota_key: format!("{pid}:{b}"),
        downloader_id: b,
        site_id: Some(site),
        ownership_tag: "tf-pk-tag".into(),
        info_hash: hash_b.into(),
        state: BoostTaskState::Seeding,
        occupied_bytes: 10,
        retained_bytes: 0,
        hr_active: Some(false),
        hr_until: None,
        hold_until: None,
        free_until: None,
        protection_state: BoostProtectionState::Eligible,
        protection_reason: None,
        observed_at: 1_800_000_000,
        expected_revision: Some(1),
        now_utc: 1_800_000_000,
    })
    .unwrap();

    // Resolving "tf-pk-tag" must bind PK tf-pk-tag (downloader A), not alias row B.
    let h_a = resolve_owned(&env, &pid, &pkg, "tf-pk-tag").await;
    assert_eq!(h_a["revision"], 1);
    let (st, body) = submit_delete_ui(
        &env,
        &pid,
        &pkg,
        "collision-pk",
        json!({"owned_task_handle": h_a["handle"], "revision": 1}),
    )
    .await;
    let accepted = assert_ok(st, &body, StatusCode::ACCEPTED);
    let op = run_op(
        &env,
        Uuid::parse_str(accepted["operation_id"].as_str().unwrap()).unwrap(),
    )
    .await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert_eq!(qb_a.deleted().len(), 1);
    assert!(qb_b.deleted().is_empty(), "B must stay untouched");

    // Stale handle with new revision & missing revision both fail closed.
    let h_b = resolve_owned(&env, &pid, &pkg, "tf-tf-pk-tag").await;
    assert_eq!(h_b["revision"], 2);
    s.upsert_boost_task_fact(&UpsertBoostTaskFactInput {
        task_fact_id: "tf-tf-pk-tag".into(),
        plugin_id: pid.clone(),
        quota_key: format!("{pid}:{b}"),
        downloader_id: b,
        site_id: Some(site),
        ownership_tag: "tf-pk-tag".into(),
        info_hash: hash_b.into(),
        state: BoostTaskState::Seeding,
        occupied_bytes: 12,
        retained_bytes: 0,
        hr_active: Some(false),
        hr_until: None,
        hold_until: None,
        free_until: None,
        protection_state: BoostProtectionState::Eligible,
        protection_reason: None,
        observed_at: 1_800_000_001,
        expected_revision: Some(2),
        now_utc: 1_800_000_001,
    })
    .unwrap();
    let (st_new_rev, b_new_rev) = submit_delete_ui(
        &env,
        &pid,
        &pkg,
        "stale-with-new-rev",
        json!({"owned_task_handle": h_b["handle"], "revision": 3}),
    )
    .await;
    assert_eq!(st_new_rev, StatusCode::CONFLICT, "{b_new_rev}");
    assert_eq!(b_new_rev["error"]["code"], "plugin.revision_conflict");
    let (st_missing_rev, b_missing_rev) = submit_delete_ui(
        &env,
        &pid,
        &pkg,
        "stale-no-rev",
        json!({"owned_task_handle": h_b["handle"]}),
    )
    .await;
    assert_eq!(st_missing_rev, StatusCode::CONFLICT, "{b_missing_rev}");
    assert_eq!(b_missing_rev["error"]["code"], "plugin.revision_conflict");
    assert!(qb_b.deleted().is_empty());

    // Caller JSON cannot spoof bound_target (both UI and non-UI).
    let (st_spoof, _, b_spoof) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/commands"),
            Some(TOKEN),
            &[("idempotency-key", "spoof-bound")],
            Some(json!({
                "kind": "downloader.delete-task",
                "payload": {
                    "task_fact_id": "tf-tf-pk-tag",
                    "bound_target": {
                        "target_kind": "task_fact",
                        "task_fact_id": "tf-tf-pk-tag",
                        "downloader_id": b,
                        "expected_revision": 3
                    }
                }
            })),
        ))
        .await;
    assert_eq!(st_spoof, StatusCode::BAD_REQUEST, "{b_spoof}");
}

#[tokio::test]
async fn replaced_task_and_ownership_only_handle_cannot_be_hijacked() {
    let env = HttpEnv::new().await;
    let hash = "abababababababababababababababababababab";
    let root_a = env._dir.path().join("dl-a");
    std::fs::create_dir_all(&root_a).unwrap();
    let qb_a = FakeQbit::start(&root_a, hash, "rep-1");
    let a = insert_qbit_downloader(&env, "A", &qb_a.url(), &root_a);
    let b = env.insert_downloader("B");
    let site = env.insert_site("ReplaceSite");
    let (pid, pkg) = setup_both_authorized(&env, a, b).await;
    let s = env.state.store();

    // Task A resolved at rev 1, then cleaned & replaced by a new fact with same hash.
    seed_cm_boost_task(
        &s,
        a,
        site,
        "rep-1",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    let h_rep = resolve_owned(&env, &pid, &pkg, hash).await;
    let (st, body) = submit_delete_ui(
        &env,
        &pid,
        &pkg,
        "enqueued-before-replace",
        json!({"owned_task_handle": h_rep["handle"], "revision": 1}),
    )
    .await;
    let accepted = assert_ok(st, &body, StatusCode::ACCEPTED);
    s.upsert_boost_task_fact(&UpsertBoostTaskFactInput {
        task_fact_id: "tf-rep-1".into(),
        plugin_id: pid.clone(),
        quota_key: format!("{pid}:{a}"),
        downloader_id: a,
        site_id: Some(site),
        ownership_tag: "rep-1".into(),
        info_hash: hash.into(),
        state: BoostTaskState::Cleaned,
        occupied_bytes: 0,
        retained_bytes: 0,
        hr_active: Some(false),
        hr_until: None,
        hold_until: None,
        free_until: None,
        protection_state: BoostProtectionState::Eligible,
        protection_reason: None,
        observed_at: 1_800_000_010,
        expected_revision: Some(1),
        now_utc: 1_800_000_010,
    })
    .unwrap();
    seed_cm_boost_task(
        &s,
        a,
        site,
        "rep-2",
        hash,
        BoostTaskState::Seeding,
        10,
        0,
        Some(false),
        None,
    );
    let op = run_op(
        &env,
        Uuid::parse_str(accepted["operation_id"].as_str().unwrap()).unwrap(),
    )
    .await;
    assert_eq!(op["state"], "rejected", "{op}");
    assert!(
        qb_a.deleted().is_empty(),
        "replaced task must not be deleted"
    );

    // Ownership-only row carries its real revision (2) and cannot be hijacked by a later fact.
    let now = 1_700_000_000i64;
    let own_hash = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
    s.accept_download_operation(&AcceptDownloadOperationInput {
        operation_id: "op-own-only".into(),
        idempotency_key: "ik-own-only".into(),
        source_kind: "boost".into(),
        subscribe_id: None,
        plugin_id: Some(pid.clone()),
        subject: pid.clone(),
        cause_id: "seed".into(),
        site_id: Some(site),
        downloader_id: Some(b),
        endpoint_fingerprint: None,
        enclosure: "https://pt.example/own-only.torrent".into(),
        ownership_tag: "tag-own-only".into(),
        info_hash: Some(own_hash.into()),
        bytes_digest: Some("dig-own-only".into()),
        verified_bytes: Some(10),
        request_digest: "req-own-only".into(),
        now_utc: now,
    })
    .unwrap();
    let rec_own = |rev_now: i64| RecordDownloadOwnershipInput {
        downloader_id: b,
        ownership_tag: "tag-own-only".into(),
        info_hash: Some(own_hash.into()),
        operation_id: "op-own-only".into(),
        subscribe_id: None,
        plugin_id: Some(pid.clone()),
        subject: pid.clone(),
        site_id: Some(site),
        enclosure: "https://pt.example/own-only.torrent".into(),
        ownership_state: DownloadOwnershipState::Owned,
        provenance_kind: DownloadProvenanceKind::CreatedFresh,
        verified_bytes: Some(10),
        bytes_digest: Some("dig-own-only".into()),
        endpoint_fingerprint: None,
        session_id: None,
        task_instance_id: None,
        fresh_creation_proof: None,
        now_utc: rev_now,
    };
    s.record_download_ownership(&rec_own(now)).unwrap();
    s.record_download_ownership(&rec_own(now + 1)).unwrap();
    let h_own = resolve_owned(&env, &pid, &pkg, "op-own-only").await;
    assert_eq!(h_own["revision"], 2, "must expose real ownership revision");
    // Later fact appears with same ownership_tag and info_hash.
    s.upsert_boost_task_fact(&UpsertBoostTaskFactInput {
        task_fact_id: "tf-late-hijack".into(),
        plugin_id: pid.clone(),
        quota_key: format!("{pid}:{b}"),
        downloader_id: b,
        site_id: Some(site),
        ownership_tag: "tag-own-only".into(),
        info_hash: own_hash.into(),
        state: BoostTaskState::Seeding,
        occupied_bytes: 10,
        retained_bytes: 0,
        hr_active: Some(false),
        hr_until: None,
        hold_until: None,
        free_until: None,
        protection_state: BoostProtectionState::Eligible,
        protection_reason: None,
        observed_at: now + 5,
        expected_revision: None,
        now_utc: now + 5,
    })
    .unwrap();
    let (st_hijack, b_hijack) = submit_delete_ui(
        &env,
        &pid,
        &pkg,
        "ownership-no-hijack",
        json!({"owned_task_handle": h_own["handle"], "revision": 2}),
    )
    .await;
    assert_eq!(st_hijack, StatusCode::NOT_FOUND, "{b_hijack}");
    assert_eq!(b_hijack["error"]["code"], "plugin.task_missing");
}

#[path = "review_925_plugins.rs"]
mod review_925_plugins;

#[path = "review_925_cleanup_snapshot.rs"]
mod review_925_cleanup_snapshot;
