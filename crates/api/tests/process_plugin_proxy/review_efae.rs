use super::*;
use api::plugins::process::ProcessPluginState;
use store::plugin_events::{EmitOutboxEventInput, OutboxDb, OutboxDeliveryStatus};

fn add_root(env: &ProxyEnv, name: &str) -> String {
    let root = env.dir.path().join(name);
    std::fs::create_dir_all(&root).unwrap();
    env.state
        .store()
        .create_library(
            MediaKind::Movie,
            name,
            &[root.to_str().unwrap()],
            "everyone",
            false,
            &[],
        )
        .unwrap()
        .id
}

fn emit(env: &ProxyEnv, id: &str, lib: &str, ts: i64) {
    let media = domain::MediaId::new().to_string();
    env.state
        .store()
        .emit_outbox_event(
            OutboxDb::Library,
            &EmitOutboxEventInput {
                event_id: id.into(),
                schema_version: 1,
                event_domain: "transfer".into(),
                event_kind: "transfer.completed".into(),
                entity_type: "media".into(),
                entity_id: media.clone(),
                entity_sequence: None,
                entity_revision: 1,
                cause_id: format!("transfer:{id}"),
                subject: "system".into(),
                site_id: None,
                subscribe_id: None,
                library_id: Some(lib.into()),
                handles_json: json!([media]).to_string(),
                payload_json: json!({"media_id":media,"library_id":lib,"relative_path":"Demo.mkv",
            "file_count":1,"total_bytes":100,"is_strm":true})
                .to_string(),
                occurred_at: ts,
                created_at: ts,
            },
        )
        .unwrap();
}

async fn debug(env: &ProxyEnv, method: &str, path: &str) -> Value {
    let (st, _, bytes) = env
        .send_raw(
            Request::builder()
                .method(method)
                .uri(format!(
                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/{path}"
                ))
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert!(st.is_success(), "{st}");
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    }
}

#[tokio::test]
async fn review_efae_removal_before_dispatch() {
    let env = ProxyEnv::new().await;
    let a = add_root(&env, "Removed");
    let b = add_root(&env, "Active");
    env.install_grant_and_enable().await;
    let t = 1_700_000_000_000;
    emit(&env, "removed-a", &a, t);
    emit(&env, "active-b", &b, t + 1);
    env.state.store().begin_library_removal(&a).unwrap();
    assert!(!env.state.store().library_accepts_work(&a).unwrap());
    for dt in [100, 200] {
        let _ = api::drain_plugin_events_for_test(&env.state, t + dt).await;
    }
    let events = debug(&env, "GET", "events").await;
    env.state.plugins().process_supervisor().stop_all().await;
    let items = events.as_array().unwrap();
    assert!(
        items.iter().any(|e| e["event_id"] == "active-b"),
        "{events}"
    );
    assert!(
        !items.iter().any(|e| e["event_id"] == "removed-a"),
        "{events}"
    );
}

#[tokio::test]
async fn review_efae_roots_after_crash() {
    let env = ProxyEnv::new().await;
    let a = add_root(&env, "Old");
    env.install_grant_and_enable().await;
    let before = debug(&env, "GET", "roots").await;
    assert!(
        before
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["library_id"] == a)
    );
    let b = add_root(&env, "New");
    env.state.store().begin_library_removal(&a).unwrap();
    let sup = env.state.plugins().process_supervisor().clone();
    let first = sup.status(PLUGIN_ID).pid.unwrap();
    debug(&env, "POST", "exit").await;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = sup.status(PLUGIN_ID);
            if status.state == ProcessPluginState::Ready && status.pid.is_some_and(|p| p != first) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let after = debug(&env, "GET", "roots").await;
    sup.stop_all().await;
    let roots = after.as_array().unwrap();
    assert!(
        roots.iter().any(|v| v["library_id"] == b),
        "{before} -> {after}"
    );
    assert!(!roots.iter().any(|v| v["library_id"] == a), "{after}");
}

#[tokio::test]
async fn review_efae_backoff_preserves_delivery_budget() {
    let env = ProxyEnv::new().await;
    let lib = add_root(&env, "Pending");
    env.install_grant_and_enable().await;
    let sup = env.state.plugins().process_supervisor().clone();
    let marker = api::plugins::process::plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID)
        .join("review-starting");
    std::fs::write(&marker, b"1").unwrap();
    let old_pid = sup.status(PLUGIN_ID).pid.unwrap();
    debug(&env, "POST", "exit").await;
    tokio::time::timeout(Duration::from_secs(17), async {
        loop {
            let st = sup.status(PLUGIN_ID);
            if st.state == ProcessPluginState::Starting && st.pid.is_some_and(|pid| pid != old_pid)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let t = 1_700_000_000_000;
    emit(&env, "waiting", &lib, t);
    let started = std::time::Instant::now();
    for _ in 0..=5 {
        let _ =
            api::drain_plugin_events_for_test(&env.state, t + started.elapsed().as_millis() as i64)
                .await;
        tokio::time::sleep(Duration::from_millis(1050)).await;
    }
    let waiting = env
        .state
        .store()
        .get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID)
        .unwrap()
        .unwrap();
    assert_eq!(sup.status(PLUGIN_ID).state, ProcessPluginState::Starting);
    std::fs::remove_file(&marker).unwrap();
    sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .unwrap();
    let _ = api::drain_plugin_events_for_test(&env.state, t + 30_000).await;
    let after = env
        .state
        .store()
        .get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID)
        .unwrap()
        .unwrap();
    let events = debug(&env, "GET", "events").await;
    sup.stop_all().await;
    eprintln!("SDK events after readiness: {events}");
    assert_eq!(
        (
            waiting.status,
            waiting.attempt_count,
            after.status,
            after.attempt_count
        ),
        (
            OutboxDeliveryStatus::Pending,
            0,
            OutboxDeliveryStatus::Delivered,
            1
        )
    );
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event_id"] == "waiting")
    );
}

async fn enqueue(env: &ProxyEnv, value: Value) {
    let (st, _, _) = env
        .send_raw(
            Request::post(format!(
                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
            ))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(value.to_string()))
            .unwrap(),
        )
        .await;
    assert!(st.is_success(), "{st}");
}

#[tokio::test]
async fn review_efae_disable_mid_page() {
    let env = ProxyEnv::new().await;
    let lib_id = add_root(&env, "Library");
    let local_file = env.dir.path().join("Library/Demo.mkv");
    std::fs::write(&local_file, b"hello world").unwrap();
    let media = domain::Media {
        id: domain::MediaId::new(),
        kind: MediaKind::Movie,
        title: "Demo".into(),
        year: Some(2024),
        original_title: None,
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
        aliases: Vec::new(),
    };
    env.state
        .store()
        .insert_media(&media)
        .expect("insert media");
    let file_id = domain::LedgerId::new();
    publish_fixture_file(
        &env.state.store(),
        &FixtureFile {
            file_id: Some(file_id),
            media_id: media.id,
            path: local_file.to_string_lossy().into_owned(),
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
    .expect("publish");

    env.install_with_refresh_grant(true).await;
    let store = env.state.store();
    let published = store.file_coverage_by_id(file_id).unwrap().unwrap().file;
    enqueue(
        &env,
        json!({"action_id":"review-hold","kind":"library_refresh",
        "paths":["/tmp/unmatched-review-hold/F.strm"]}),
    )
    .await;
    enqueue(&env, json!({"action_id":"late-replace","kind":"replace_with_strm",
        "library_id":lib_id,"file_id":file_id.to_string(),"file_revision":published.version.revision,
        "source_version":published.version.source_version,"relative_path":"Demo.mkv",
        "strm_url":"http://127.0.0.1:18765/api/v1/plugins/cm.fixture/public/play/redirect",
        "delete_local":true,"expected_size_bytes":11})).await;
    let pdata = api::plugins::process::plugin_data_dir(store.data_dir(), PLUGIN_ID);
    let st = env.state.clone();
    let task = tokio::spawn(async move {
        api::plugins::process::action_consumer::drain_pending_actions(&st, PLUGIN_ID).await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !pdata.join("review-entered").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let rev = store.get_plugin(PLUGIN_ID).unwrap().unwrap().revision;
    let path = format!("/api/v1/plugins/{PLUGIN_ID}/disable");
    let revision = format!("\"{rev}\"");
    let disable = env.post_json(&path, &revision, json!({}));
    let release = async {
        tokio::time::timeout(Duration::from_secs(3), async {
            while store.get_plugin(PLUGIN_ID).unwrap().unwrap().lifecycle
                == store::plugins::PluginLifecycle::Enabled
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        std::fs::write(pdata.join("review-release"), b"1").unwrap();
    };
    let ((status, reply), _) = tokio::join!(disable, release);
    let _ = task.await.unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["state"], "succeeded", "{reply}");
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "review-hold")
            .unwrap()
            .is_some()
    );
    let late = store.get_action_receipt(PLUGIN_ID, "late-replace").unwrap();
    assert!(
        local_file.is_file() && !local_file.with_extension("strm").exists() && late.is_none(),
        "local={} strm={} late outcome={:?}",
        local_file.is_file(),
        local_file.with_extension("strm").exists(),
        late.map(|r| r.outcome)
    );
}

async fn wait_marker(path: &std::path::Path) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("marker missing: {}", path.display()));
}

// Isolate a synchronous lock regression from all other tests in this binary.
#[tokio::test]
async fn review_efae_duplicate_action() {
    use api::plugins::process::action_consumer::{drain_pending_actions, spawn_action_loop};
    const CHILD: &str = "CM_REVIEW_DUPLICATE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process_plugin_proxy::review_efae::review_efae_duplicate_action",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(40);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("isolated test did not exit");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            child.wait().unwrap().success(),
            "isolated duplicate delivery failed"
        );
        return;
    }
    let env = ProxyEnv::new().await;
    let lib = add_root(&env, "Dup");
    let folder = env.dir.path().join("Dup/Title");
    std::fs::create_dir_all(&folder).unwrap();
    env.install_with_refresh_grant(true).await;
    let store = env.state.store();
    let data = api::plugins::process::plugin_data_dir(store.data_dir(), PLUGIN_ID);
    let markers = data.clone();
    let state = env.state.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    // The host supervisor stays on the test runtime, independent of the consumer.
    let consumer = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let watcher = spawn_action_loop(state.clone());
                wait_marker(&markers.join("review-entered")).await;
                let result = drain_pending_actions(&state, PLUGIN_ID).await;
                let _ = tx.send(result);
                wait_marker(&markers.join("review-acked")).await;
                watcher.abort();
            });
    });
    wait_marker(&data.join("review-stream")).await;
    enqueue(
        &env,
        json!({"action_id":"review-hold", "kind":"library_refresh",
        "paths":[folder.join("Title.strm")]}),
    )
    .await;
    wait_marker(&data.join("review-polled")).await;
    let poll = tokio::time::timeout(Duration::from_secs(2), rx).await;
    std::fs::write(data.join("review-release"), b"1").unwrap();
    wait_marker(&data.join("review-acked")).await;
    env.state.plugins().process_supervisor().stop_all().await;
    assert!(
        store
            .get_action_receipt(PLUGIN_ID, "review-hold")
            .unwrap()
            .is_some()
    );
    assert_eq!(store.scan_operations_for_library(&lib).unwrap().len(), 1);
    assert_eq!(
        poll.expect("poll blocked after SDK returned the unacknowledged SSE action")
            .unwrap()
            .unwrap(),
        1
    );
    consumer.join().unwrap();
}

#[tokio::test]
async fn review_efae_event_without_library_read_strips_local_path() {
    use store::plugin_events::{
        ClaimDueDeliveriesInput, EmitOutboxEventInput, OutboxDb, SeedSubscriberDeliveriesInput,
    };
    let env = ProxyEnv::new().await;
    let lib = add_root(&env, "NoRead");
    let store = env.state.store();
    let roots = store.list_library_roots().unwrap();
    let root = roots.iter().find(|r| r.library_id == lib).unwrap();
    let file_path = root.path.join("Movie/Movie.mkv");
    std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
    std::fs::write(&file_path, b"video").unwrap();
    // Install and enable, then revoke `library:read` so only `events:transfer.completed` remains.
    env.install_grant_and_enable().await;
    {
        let conn = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
        conn.execute(
            "DELETE FROM plugin_grants WHERE plugin_id = ?1 AND capability = 'library:read'",
            rusqlite::params![PLUGIN_ID],
        )
        .unwrap();
    }
    store
        .emit_outbox_event(
            OutboxDb::Library,
            &EmitOutboxEventInput {
                event_id: "evt-no-read".into(),
                schema_version: 1,
                event_domain: "transfer".into(),
                event_kind: "transfer.completed".into(),
                entity_type: "media".into(),
                entity_id: "m-1".into(),
                entity_sequence: None,
                entity_revision: 1,
                cause_id: "c-no-read".into(),
                subject: "system".into(),
                site_id: None,
                subscribe_id: None,
                library_id: Some(lib.clone()),
                handles_json: "[]".into(),
                payload_json: json!({
                    "library_id": lib,
                    "root_id": root.id,
                    "relative_path": "Movie/Movie.mkv",
                    "local_path": file_path.to_string_lossy(),
                })
                .to_string(),
                occurred_at: 1_000,
                created_at: 1_000,
            },
        )
        .unwrap();
    store
        .seed_event_fanout(
            OutboxDb::Library,
            &SeedSubscriberDeliveriesInput {
                event_id: "evt-no-read".into(),
                plugin_ids: vec![PLUGIN_ID.into()],
                next_attempt_at: 1_000,
                now_ms: 1_000,
            },
        )
        .unwrap();
    let claimed = store
        .claim_due_deliveries(
            OutboxDb::Library,
            &ClaimDueDeliveriesInput {
                plugin_id: Some(PLUGIN_ID.into()),
                now_ms: 1_000,
                lease_duration_ms: 5_000,
                limit: Some(1),
            },
        )
        .unwrap();
    let outcome = api::plugins::process::event_delivery::deliver_to_process_plugin_for_test(
        store,
        env.state.plugins(),
        PLUGIN_ID,
        &claimed[0],
    )
    .await;
    assert!(matches!(
        outcome,
        Some(api::plugins::process::event_delivery::ProcessEventOutcome::Delivered)
    ));
    let events = debug(&env, "GET", "events").await;
    env.state.plugins().process_supervisor().stop_all().await;
    let ev = events
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event_id"] == "evt-no-read")
        .expect("missing delivered event");
    assert!(
        ev.get("local_path").is_none(),
        "local_path must be stripped without library:read: {ev}"
    );
}

#[tokio::test]
async fn review048a_queue() {
    let env = ProxyEnv::new().await;
    let a = add_root(&env, "Gone");
    let b = add_root(&env, "Live");
    env.install_with_refresh_grant(true).await;
    let s = env.state.store();
    for (id, lib) in [("first", &a), ("second", &b)] {
        enqueue(
            &env,
            json!({"action_id":id,"kind":"library_refresh","library_id":lib}),
        )
        .await;
    }
    s.begin_library_removal(&a).unwrap();
    assert!(!s.library_accepts_work(&a).unwrap());
    assert!(s.library_accepts_work(&b).unwrap());
    for _ in 0..3 {
        let n =
            api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
                .await
                .unwrap();
        eprintln!("drained {n}");
    }
    let outcome = |id| {
        s.get_action_receipt(PLUGIN_ID, id)
            .unwrap()
            .map(|r| r.outcome)
    };
    let got = (
        outcome("first"),
        outcome("second"),
        s.scan_operations_for_library(&b).unwrap().len(),
    );
    env.state.plugins().process_supervisor().stop_all().await;
    use store::plugins::PluginActionOutcome::{Applied, Rejected};
    assert_eq!(got, (Some(Rejected), Some(Applied), 1));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review048a_cancel_before_register() {
    let env = ProxyEnv::new().await;
    let lib_id = add_root(&env, "Library");
    let local_file = env.dir.path().join("Library/Demo.mkv");
    std::fs::write(&local_file, b"hello world").unwrap();
    let media = domain::Media {
        id: domain::MediaId::new(),
        kind: MediaKind::Movie,
        title: "Demo".into(),
        year: Some(2024),
        original_title: None,
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
        aliases: Vec::new(),
    };
    env.state
        .store()
        .insert_media(&media)
        .expect("insert media");
    let file_id = domain::LedgerId::new();
    publish_fixture_file(
        &env.state.store(),
        &FixtureFile {
            file_id: Some(file_id),
            media_id: media.id,
            path: local_file.to_string_lossy().into_owned(),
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
    .expect("publish");

    env.install_with_refresh_grant(true).await;
    let store = env.state.store();
    let published = store.file_coverage_by_id(file_id).unwrap().unwrap().file;
    enqueue(&env, json!({"action_id":"late-replace","kind":"replace_with_strm",
        "library_id":lib_id,"file_id":file_id.to_string(),"file_revision":published.version.revision,
        "source_version":published.version.source_version,"relative_path":"Demo.mkv",
        "strm_url":"http://127.0.0.1:18765/api/v1/plugins/cm.fixture/public/play/redirect",
        "delete_local":true,"expected_size_bytes":11})).await;
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = store.clone();
    let worker = std::thread::spawn(move || {
        blocker.with_writer(store::Db::Library, |_| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(6));
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();

    let st = env.state.clone();
    let task = tokio::spawn(async move {
        api::plugins::process::action_consumer::drain_pending_actions(&st, PLUGIN_ID).await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while store.writer_waiters(store::Db::Library) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let rev = store.get_plugin(PLUGIN_ID).unwrap().unwrap().revision;
    let path = format!("/api/v1/plugins/{PLUGIN_ID}/disable");
    let revision = format!("\"{rev}\"");
    let disable = env.post_json(&path, &revision, json!({}));
    let release = async {
        tokio::time::timeout(Duration::from_secs(3), async {
            while store.get_plugin(PLUGIN_ID).unwrap().unwrap().lifecycle
                == store::plugins::PluginLifecycle::Enabled
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        release_tx.send(()).unwrap();
    };
    let ((status, reply), _) = tokio::join!(disable, release);
    let _ = task.await.unwrap();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["state"], "succeeded", "{reply}");
    worker.join().unwrap().unwrap();
    let late = store.get_action_receipt(PLUGIN_ID, "late-replace").unwrap();
    assert!(
        local_file.is_file() && !local_file.with_extension("strm").exists() && late.is_none(),
        "local={} strm={} late outcome={:?}",
        local_file.is_file(),
        local_file.with_extension("strm").exists(),
        late.map(|r| r.outcome)
    );
}

#[tokio::test]
async fn review048a_pre_start() {
    let env = ProxyEnv::new().await;
    let lib = add_root(&env, "Pending");
    env.install_grant_and_enable().await;
    let sup = env.state.plugins().process_supervisor().clone();
    sup.stop_plugin(PLUGIN_ID).await.unwrap();
    let t = 1_700_000_000_000;
    emit(&env, "waiting", &lib, t);
    for n in 0..=5 {
        let _ = api::drain_plugin_events_for_test(&env.state, t + n * 60_000).await;
    }
    let waiting = env
        .state
        .store()
        .get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID)
        .unwrap()
        .unwrap();
    api::plugins::process::lifecycle::start_enabled_process_plugins_on_startup(&env.state).await;
    sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .unwrap();
    let _ = api::drain_plugin_events_for_test(&env.state, t + 400_000).await;
    let after = env
        .state
        .store()
        .get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID)
        .unwrap()
        .unwrap();
    let events = debug(&env, "GET", "events").await;
    sup.stop_all().await;
    eprintln!("SDK events after readiness: {events}");
    assert_eq!(
        (
            waiting.status,
            waiting.attempt_count,
            after.status,
            after.attempt_count
        ),
        (
            OutboxDeliveryStatus::Pending,
            0,
            OutboxDeliveryStatus::Delivered,
            1
        )
    );
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event_id"] == "waiting")
    );
}

async fn review048a_request(
    env: &ProxyEnv,
    method: &str,
    url: &str,
    body: Value,
) -> (StatusCode, Value) {
    let (status, _, bytes) = env
        .send_raw(
            Request::builder()
                .method(method)
                .uri(url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
    (status, serde_json::from_slice(&bytes).unwrap())
}
#[tokio::test]
async fn review048a_update_roots() {
    let env = ProxyEnv::new().await;
    let id = add_root(&env, "Original");
    env.install_grant_and_enable().await;
    let sup = env.state.plugins().process_supervisor().clone();
    let before = sup.status(PLUGIN_ID).pid.unwrap();
    let url = format!("/api/v1/libraries/{id}");
    let target = env.dir.path().join("Replacement");
    std::fs::create_dir_all(&target).unwrap();
    let (status, body) =
        review048a_request(&env, "PATCH", &url, json!({"root_paths":[target]})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let op = body["data"]["operation_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let (_, body) =
                review048a_request(&env, "GET", &format!("{url}/operations/{op}"), Value::Null)
                    .await;
            if body["data"]["state"] == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        env.state
            .store()
            .get_library(&id)
            .unwrap()
            .unwrap()
            .root_paths,
        vec![target.clone()]
    );
    let updated = |events: &Value| {
        events.as_array().unwrap().iter().any(|v| {
            v["event_kind"] == "host.libraries.updated" && v.to_string().contains("Replacement")
        })
    };
    let wait = || async {
        for _ in 0..40 {
            let events = debug(&env, "GET", "events").await;
            if updated(&events) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    };
    let root_update = wait().await;
    if !root_update {
        let (s, _) = review048a_request(&env, "PATCH", &url, json!({"name":"Renamed"})).await;
        assert_eq!(s, StatusCode::OK);
        assert!(wait().await, "control failed");
    }
    let after = sup.status(PLUGIN_ID).pid;
    sup.stop_all().await;
    assert_eq!(after, Some(before));
    assert!(root_update, "only rename notified the running process");
}
#[tokio::test]
async fn review048a_control_live_queue() {
    let env = ProxyEnv::new().await;
    let id = add_root(&env, "Live");
    env.install_with_refresh_grant(true).await;
    enqueue(
        &env,
        json!({"action_id":"control","kind":"library_refresh","library_id":id}),
    )
    .await;
    api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
        .await
        .unwrap();
    let store = env.state.store();
    let outcome = store
        .get_action_receipt(PLUGIN_ID, "control")
        .unwrap()
        .map(|r| r.outcome);
    let count = store.scan_operations_for_library(&id).unwrap().len();
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(outcome, Some(store::plugins::PluginActionOutcome::Applied));
    assert_eq!(count, 1);
}

#[tokio::test]
async fn review048a_ctrl_lost_ack_replays_applied_after_library_delete() {
    let env = ProxyEnv::new().await;
    let id = add_root(&env, "Gone");
    env.install_with_refresh_grant(true).await;
    let store = env.state.store();
    store
        .record_action_receipt(&store::plugins::RecordPluginActionReceipt {
            plugin_id: PLUGIN_ID.into(),
            action_id: "already-applied".into(),
            action_kind: "library_refresh".into(),
            library_id: Some(id.clone()),
            root_id: None,
            relative_path: None,
            outcome: store::plugins::PluginActionOutcome::Applied,
            detail: None,
            created_at: 1000,
        })
        .unwrap();
    store.begin_library_removal(&id).unwrap();
    enqueue(
        &env,
        json!({"action_id":"already-applied","kind":"library_refresh","library_id":id}),
    )
    .await;
    api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
        .await
        .unwrap();
    let outcome = store
        .get_action_receipt(PLUGIN_ID, "already-applied")
        .unwrap()
        .map(|r| r.outcome);
    env.state.plugins().process_supervisor().stop_all().await;
    assert_eq!(outcome, Some(store::plugins::PluginActionOutcome::Applied));
}

#[tokio::test]
async fn review048a_ctrl_unauthorized_library_not_leaked_in_roots_event() {
    let env = ProxyEnv::new().await;
    let allowed = add_root(&env, "Allowed");
    let secret = add_root(&env, "SecretVault");
    env.install_grant_and_enable().await;
    // Disable to narrow grants strictly to `allowed`, then re-enable.
    let store = env.state.store();
    let rev = store.get_plugin(PLUGIN_ID).unwrap().unwrap().revision;
    let (ds, dr) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/disable"),
            &format!("\"{rev}\""),
            json!({}),
        )
        .await;
    assert_eq!(ds, StatusCode::ACCEPTED, "{dr}");
    let cur = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
    store
        .replace_plugin_grants(
            PLUGIN_ID,
            &cur.package_hash,
            cur.revision,
            &[
                store::plugins::PluginGrant {
                    capability: "library:read".into(),
                    scope: store::plugins::PluginGrantScope::Object {
                        kind: "library".into(),
                        id: allowed.clone(),
                    },
                    sensitive: false,
                },
                store::plugins::PluginGrant {
                    capability: "events:host.libraries.updated".into(),
                    scope: store::plugins::PluginGrantScope::Global,
                    sensitive: false,
                },
            ],
        )
        .unwrap();
    let rev = store.get_plugin(PLUGIN_ID).unwrap().unwrap().revision;
    let (es, er) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/enable"),
            &format!("\"{rev}\""),
            json!({}),
        )
        .await;
    assert_eq!(es, StatusCode::ACCEPTED, "{er}");
    env.state
        .plugins()
        .process_supervisor()
        .wait_ready(PLUGIN_ID, Duration::from_secs(10))
        .await
        .unwrap();
    let (s, _) = review048a_request(
        &env,
        "PATCH",
        &format!("/api/v1/libraries/{secret}"),
        json!({"name": "SecretRenamed"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let mut leaked = false;
    let mut saw_allowed = false;
    for _ in 0..20 {
        let events = debug(&env, "GET", "events").await;
        for ev in events.as_array().into_iter().flatten() {
            if ev["event_kind"] == "host.libraries.updated" {
                let text = ev.to_string();
                if text.contains("SecretVault") || text.contains("SecretRenamed") {
                    leaked = true;
                }
                if text.contains("Allowed") {
                    saw_allowed = true;
                }
            }
        }
        if saw_allowed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    env.state.plugins().process_supervisor().stop_all().await;
    assert!(saw_allowed, "authorized library missing from event");
    assert!(
        !leaked,
        "unauthorized library leaked into host.libraries.updated"
    );
}

#[tokio::test]
async fn review048a_ctrl_real_send_failures_still_dead_letter() {
    let env = ProxyEnv::new().await;
    let lib = add_root(&env, "FailLib");
    env.install_grant_and_enable().await;
    // Swap the running plugin binary with a crashing stub or stop and mark unavailable
    // via a socket that returns HTTP 500 on POST /events? Even simpler: stop listener
    // by killing the child with Degraded or test `send_prepared_process_event` retry count
    // through `drain_plugin_events_for_test` while the plugin socket refuses / fails.
    let sup = env.state.plugins().process_supervisor().clone();
    // Request a failing /events response by removing the socket file while Ready.
    let sock = sup.status(PLUGIN_ID).socket_path.unwrap();
    let _ = std::fs::remove_file(&sock);
    let t = 1_700_000_000_000;
    emit(&env, "dead-evt", &lib, t);
    for step in 0..6 {
        let _ = api::drain_plugin_events_for_test(&env.state, t + step * 120_000).await;
    }
    let rec = env
        .state
        .store()
        .get_delivery_receipt(OutboxDb::Library, "dead-evt", PLUGIN_ID)
        .unwrap()
        .unwrap();
    sup.stop_all().await;
    assert_eq!(rec.status, OutboxDeliveryStatus::DeadLetter);
    assert!(rec.attempt_count >= 5);
}
