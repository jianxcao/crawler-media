use super::{
    HttpEnv, StatusCode, TOKEN, assert_err, assert_ok, assert_paged, build_task_package, json,
    plugin_http_support, req_json,
};
use serde_json::Value;

const PID: &str = "org.example.r34-jobs";

fn binding_id(env: &HttpEnv) -> domain::PluginTaskBindingId {
    let b = env
        .state
        .store()
        .get_plugin_task_binding(PID, "sync")
        .unwrap()
        .unwrap();
    domain::PluginTaskBindingId::from_uuid(b.binding_id)
}

async fn enable_schedule(env: &HttpEnv, key: &str) {
    let binding = env
        .state
        .store()
        .get_plugin_task_binding(PID, "sync")
        .unwrap()
        .unwrap();
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/tasks/sync/update"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{}\"", binding.definition_revision)),
                ("idempotency-key", key),
            ],
            Some(json!({"enabled":true, "schedule":{"interval_secs":600}, "config":{}})),
        ))
        .await;
    assert_eq!(
        assert_ok(status, &body, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );
}

async fn installed() -> (HttpEnv, Vec<u8>) {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package(PID, "1.0.0", 1, false);
    let detail = env.install_pkg(&pkg, json!([])).await;
    env.enable_plugin(PID, detail["revision"].as_i64().unwrap(), "round34-enable")
        .await;
    enable_schedule(&env, "round34-schedule").await;
    (env, pkg)
}

#[tokio::test]
async fn round34_uninstall_retries_exact_jobs_cleanup_after_busy_restart() {
    let (env, pkg) = installed().await;
    let old = binding_id(&env);
    let old_identity = jobs::JobIdentity::plugin_task(old);
    let initial_revision = env.get_plugin_rev(PID).await;
    env.disable_plugin(PID, initial_revision, "round34-disable")
        .await;
    let disabled_revision = env.get_plugin_rev(PID).await;
    let jobs = env.state.jobs();
    assert!(
        jobs.acquire()
            .unwrap()
            .def_for_identity(old_identity)
            .unwrap()
            .is_some()
    );

    let (ready, locked) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let _reservation = jobs.reserve().unwrap();
        ready.send(()).unwrap();
        let _ = wait.recv();
    });
    locked.await.unwrap();
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/uninstall"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{disabled_revision}\"")),
                ("idempotency-key", "round34-uninstall"),
            ],
            Some(json!({"remove_private_data":false})),
        ))
        .await;
    release.send(()).unwrap();
    thread.join().unwrap();
    assert_eq!(
        assert_ok(status, &body, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );
    assert!(
        env.state
            .jobs()
            .acquire()
            .unwrap()
            .def_for_identity(old_identity)
            .unwrap()
            .is_some()
    );

    let detail = env.install_pkg(&pkg, json!([])).await;
    env.enable_plugin(
        PID,
        detail["revision"].as_i64().unwrap(),
        "round34-enable-again",
    )
    .await;
    enable_schedule(&env, "round34-schedule-again").await;
    let new = binding_id(&env);
    assert_ne!(new, old);
    let HttpEnv {
        _dir, state, app, ..
    } = env;
    drop(app);
    drop(state);
    let reopened = plugin_http_support::build_state(_dir.path());
    for _ in 0..2 {
        api::plugins::recover_startup(&reopened).unwrap();
        let jobs = reopened.jobs();
        let queue = jobs.acquire().unwrap();
        assert!(
            queue.def_for_identity(old_identity).unwrap().is_none(),
            "old binding {old} survived restart"
        );
        assert!(
            queue
                .def_for_identity(jobs::JobIdentity::plugin_task(new))
                .unwrap()
                .is_some()
        );
    }
}

async fn run(env: &HttpEnv, n: usize, revision: i64) -> String {
    let (status, _, body) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{PID}/tasks/sync/run"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{revision}\"")),
                ("idempotency-key", &format!("round34-run-{n}")),
            ],
            Some(json!({"input":{}})),
        ))
        .await;
    assert_ok(status, &body, StatusCode::ACCEPTED)["operation_id"]
        .as_str()
        .unwrap()
        .into()
}

async fn receipts(env: &HttpEnv, cursor: Option<&str>) -> (Vec<Value>, Option<String>) {
    let url = format!(
        "/api/v1/plugins/{PID}/tasks/sync/receipts?limit=5{}",
        cursor.map(|id| format!("&cursor={id}")).unwrap_or_default()
    );
    let (status, _, body) = env
        .send(req_json("GET", &url, Some(TOKEN), &[], None))
        .await;
    let (rows, next) = assert_paged(status, &body);
    (rows, next)
}

#[tokio::test]
async fn round34_receipts_are_newest_first_across_stable_pages() {
    let (env, _) = installed().await;
    let rev = env
        .state
        .store()
        .get_plugin_task_binding(PID, "sync")
        .unwrap()
        .unwrap()
        .definition_revision;
    let first = receipts(&env, None).await.0.remove(0)["operation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut expected = Vec::new();
    for n in 0..32 {
        expected.push(run(&env, n, rev).await);
    }
    expected.reverse();
    expected.push(first);
    let (mut rows, mut cursor) = receipts(&env, None).await;
    assert_eq!(rows[0]["operation_id"], expected[0]);
    let newer = run(&env, 32, rev).await;
    let mut pages = 1;
    while let Some(id) = cursor {
        assert!(pages < 10);
        let (page, next) = receipts(&env, Some(&id)).await;
        rows.extend(page);
        cursor = next;
        pages += 1;
    }
    let ids: Vec<_> = rows
        .iter()
        .map(|row| row["operation_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, expected);
    assert_eq!(receipts(&env, None).await.0[0]["operation_id"], newer);

    let url = format!(
        "/api/v1/plugins/{PID}/tasks/sync/receipts?cursor={}",
        uuid::Uuid::nil()
    );
    let (status, _, body) = env
        .send(req_json("GET", &url, Some(TOKEN), &[], None))
        .await;
    assert_err(
        status,
        &body,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );
}
