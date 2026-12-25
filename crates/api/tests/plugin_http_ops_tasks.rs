#[path = "plugin_http_support/mod.rs"]
mod plugin_http_support;

use axum::http::StatusCode;
use plugin_http_support::{
    HttpEnv, TOKEN, admin_id, assert_err, assert_ok, assert_paged, etag, location,
    pkg::{build_task_package, build_task_package_custom},
    req_json,
};
use serde_json::json;
use store::plugins::{
    AcceptPluginOperation, CanonicalPluginRequest, PluginCommandCause, PluginSubject,
};
use uuid::Uuid;

#[tokio::test]
async fn operations_get_400_and_404_routes() {
    let env = HttpEnv::new().await;
    let (st_bad, _, b_bad) = env
        .send(req_json(
            "GET",
            "/api/v1/plugin-operations/not-a-uuid",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_err(
        st_bad,
        &b_bad,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );

    let missing = Uuid::new_v4();
    let (st_404, _, b_404) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugin-operations/{missing}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_err(
        st_404,
        &b_404,
        StatusCode::NOT_FOUND,
        "plugin.operation_missing",
    );
}

#[tokio::test]
async fn operations_get_etag_cancel_and_resume_routes() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package("org.example.ops", "1.0.0", 1, false);
    let rev = env.install_pkg(&pkg, json!([])).await["revision"]
        .as_i64()
        .unwrap();

    let acc = env
        .state
        .store()
        .accept_plugin_operation(&AcceptPluginOperation {
            plugin_id: Some("org.example.ops".into()),
            subject: PluginSubject::User(admin_id()),
            idempotency_key: "planted-op".into(),
            request: CanonicalPluginRequest {
                method: "POST".into(),
                path: "/plugins/org.example.ops/commands".into(),
                body_digest: [7u8; 32],
            },
            kind: "disable".into(),
            expected_revision: Some(rev),
            expected_generation: None,
            cause: PluginCommandCause::root("planted"),
        })
        .unwrap();
    let op_id = acc.operation.operation_id;

    let (st_g, h_g, b_g) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugin-operations/{op_id}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let op_rev = assert_ok(st_g, &b_g, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();
    assert_eq!(etag(&h_g), format!("\"{op_rev}\""));

    let (st_c, h_c, b_c) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugin-operations/{op_id}/cancel"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{op_rev}\"")),
                ("idempotency-key", "op-cancel-1"),
            ],
            Some(json!({ "reason": "abort" })),
        ))
        .await;
    let canceled = assert_ok(st_c, &b_c, StatusCode::ACCEPTED);
    assert_eq!(location(&h_c), format!("/api/v1/plugin-operations/{op_id}"));
    assert_eq!(canceled["state"], "cancelled");

    let rev_c = canceled["revision"].as_i64().unwrap();
    let (st_r, _, b_r) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugin-operations/{op_id}/resume"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev_c}\"")),
                ("idempotency-key", "op-resume-1"),
            ],
            Some(json!({ "evidence_ref": "check-1" })),
        ))
        .await;
    assert_err(st_r, &b_r, StatusCode::CONFLICT, "plugin.revision_conflict");
}

#[tokio::test]
async fn tasks_list_update_and_interval_validation() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package("org.example.tskup", "1.0.0", 1, false);
    let detail = env.install_pkg(&pkg, json!([])).await;
    env.enable_plugin(
        "org.example.tskup",
        detail["revision"].as_i64().unwrap(),
        "en-tskup",
    )
    .await;

    let (st_lt, _, b_lt) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.tskup/tasks",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let (tasks, next) = assert_paged(st_lt, &b_lt);
    assert_eq!(tasks.len(), 1);
    assert_eq!(next, None);
    let def_rev0 = tasks[0]["definition_revision"].as_i64().unwrap();

    let (st_bad, _, b_bad) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.tskup/tasks/sync/update",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{def_rev0}\"")),
                ("idempotency-key", "tsk-bad"),
            ],
            Some(json!({
                "enabled": true, "schedule": { "interval_secs": 10 }, "config": { "action": "pull" }
            })),
        ))
        .await;
    assert_err(
        st_bad,
        &b_bad,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );

    let (st_up, h_up, b_up) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.tskup/tasks/sync/update", Some(TOKEN), &[("if-match", &format!("\"{def_rev0}\"")), ("idempotency-key", "tsk-up-1")], Some(json!({
            "enabled": true, "schedule": { "interval_secs": 120 }, "config": { "action": "pull" }
        }))))
        .await;
    assert_ok(st_up, &b_up, StatusCode::ACCEPTED);
    assert!(location(&h_up).starts_with("/api/v1/plugin-operations/"));

    let (st_lt2, _, b_lt2) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.tskup/tasks",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let (tasks2, _) = assert_paged(st_lt2, &b_lt2);
    assert!(tasks2[0]["definition_revision"].as_i64().unwrap() > def_rev0);
}

#[tokio::test]
async fn tasks_run_and_receipts_cursor_pagination() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package("org.example.tskrun", "1.0.0", 1, false);
    let detail = env.install_pkg(&pkg, json!([])).await;
    env.enable_plugin(
        "org.example.tskrun",
        detail["revision"].as_i64().unwrap(),
        "en-tsk",
    )
    .await;

    let (st_lt0, _, b_lt0) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.tskrun/tasks",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let def_rev0 = assert_paged(st_lt0, &b_lt0).0[0]["definition_revision"]
        .as_i64()
        .unwrap();

    let (st_up, _, b_up) = env
        .send(req_json("POST", "/api/v1/plugins/org.example.tskrun/tasks/sync/update", Some(TOKEN), &[("if-match", &format!("\"{def_rev0}\"")), ("idempotency-key", "tsk-up-run")], Some(json!({
            "enabled": true, "schedule": { "interval_secs": 120 }, "config": { "action": "pull" }
        }))))
        .await;
    assert_ok(st_up, &b_up, StatusCode::ACCEPTED);
    let (st_lt, _, b_lt) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.tskrun/tasks",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let def_rev1 = assert_paged(st_lt, &b_lt).0[0]["definition_revision"]
        .as_i64()
        .unwrap();

    let (st_run, h_run, b_run) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.tskrun/tasks/sync/run",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{def_rev1}\"")),
                ("idempotency-key", "tsk-run-1"),
            ],
            Some(json!({ "input": { "action": "manual" } })),
        ))
        .await;
    let op_run = assert_ok(st_run, &b_run, StatusCode::ACCEPTED);
    assert!(location(&h_run).starts_with("/api/v1/plugin-operations/"));
    assert!(op_run["job_id"].as_str().is_some());

    let (st_rc, _, b_rc) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.tskrun/tasks/sync/receipts?limit=10",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_paged(st_rc, &b_rc);
    let (st_rc_bad, _, b_rc_bad) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.tskrun/tasks/sync/receipts?cursor=not-uuid",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_err(
        st_rc_bad,
        &b_rc_bad,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );
}

#[tokio::test]
async fn commands_submit_supported_and_unsupported_422() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package_custom(
        "org.example.cmd",
        "1.0.0",
        1,
        false,
        None,
        false,
        &["command:schedule.set", "command:indexer.rss"],
    );
    let grants = json!([
        { "capability": "command:schedule.set", "scope": "Global", "sensitive": false },
        { "capability": "command:indexer.rss", "scope": "Global", "sensitive": false }
    ]);
    let detail = env.install_pkg(&pkg, grants).await;
    env.enable_plugin(
        "org.example.cmd",
        detail["revision"].as_i64().unwrap(),
        "en-cmd",
    )
    .await;

    let (st_g, _, b_g) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.cmd",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let rev = assert_ok(st_g, &b_g, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();

    // Ungranted command fails with 403 plugin.forbidden BEFORE supports_kind (Caveat #3).
    let (st_403, _, b_403) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.cmd/commands",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", "cmd-403"),
            ],
            Some(json!({ "kind": "downloader.delete-files", "payload": {} })),
        ))
        .await;
    assert_err(st_403, &b_403, StatusCode::FORBIDDEN, "plugin.forbidden");

    let (st_422, _, b_422) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.cmd/commands",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", "cmd-422"),
            ],
            Some(json!({ "kind": "indexer.rss", "payload": {} })),
        ))
        .await;
    assert_err(
        st_422,
        &b_422,
        StatusCode::UNPROCESSABLE_ENTITY,
        "plugin.unsupported_command",
    );

    let (st_ok, h_ok, b_ok) = env
        .send(req_json(
            "POST",
            "/api/v1/plugins/org.example.cmd/commands",
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", "cmd-set-1"),
            ],
            Some(json!({
                "kind": "schedule.set",
                "payload": { "task_id": "sync", "interval_secs": 180, "enabled": true },
                "targets": [{ "kind": "global" }],
                "evidence_ref": "admin-panel"
            })),
        ))
        .await;
    let op = assert_ok(st_ok, &b_ok, StatusCode::ACCEPTED);
    assert!(location(&h_ok).starts_with("/api/v1/plugin-operations/"));
    assert_eq!(op["state"], "queued");
}

#[tokio::test]
async fn audit_filtering_and_cursor_pagination() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package("org.example.aud", "1.0.0", 1, false);
    let detail = env.install_pkg(&pkg, json!([])).await;
    env.enable_plugin(
        "org.example.aud",
        detail["revision"].as_i64().unwrap(),
        "aud-en",
    )
    .await;
    let (_, _, b_g) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.aud",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let rev1 = b_g["data"]["revision"].as_i64().unwrap();
    env.disable_plugin("org.example.aud", rev1, "aud-dis").await;

    let (st_a1, _, b_a1) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.aud/audit?limit=2&from=2020-01-01T00:00:00Z",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let (items1, next1) = assert_paged(st_a1, &b_a1);
    assert_eq!(items1.len(), 2);
    let c1 = next1.unwrap();
    let (st_a2, _, b_a2) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/org.example.aud/audit?limit=2&cursor={c1}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert!(!assert_paged(st_a2, &b_a2).0.is_empty());

    let (st_act, _, b_act) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.aud/audit?action=enable",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(assert_paged(st_act, &b_act).0.len(), 1);

    for bad_q in ["cursor=bad", "from=not-a-ts", "offset=5", "limit=201"] {
        let (st_bad, _, b_bad) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/org.example.aud/audit?{bad_q}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        assert_err(
            st_bad,
            &b_bad,
            StatusCode::BAD_REQUEST,
            "plugin.invalid_input",
        );
    }
}

#[tokio::test]
async fn metrics_endpoint_and_validation() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pkg = build_task_package("org.example.met", "1.0.0", 1, false);
    env.install_pkg(&pkg, json!([])).await;

    let (st_m, _, b_m) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.met/metrics?window_secs=60",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(assert_ok(st_m, &b_m, StatusCode::OK)["window_secs"], 60);

    let (st_mb, _, b_mb) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.met/metrics?window_secs=0",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_err(
        st_mb,
        &b_mb,
        StatusCode::BAD_REQUEST,
        "plugin.invalid_input",
    );
}

#[tokio::test]
async fn audit_remains_readable_after_plugin_uninstall() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let pid = "org.example.auduninst";
    let pkg = build_task_package(pid, "1.0.0", 1, false);
    let d0 = env.install_pkg(&pkg, json!([])).await;
    let rev = d0["revision"].as_i64().unwrap();
    let (st_u, _, b_u) = env
        .send(req_json(
            "POST",
            &format!("/api/v1/plugins/{pid}/uninstall"),
            Some(TOKEN),
            &[
                ("if-match", &format!("\"{rev}\"")),
                ("idempotency-key", "aud-un-1"),
            ],
            Some(json!({ "remove_private_data": true })),
        ))
        .await;
    assert_eq!(
        assert_ok(st_u, &b_u, StatusCode::ACCEPTED)["state"],
        "succeeded"
    );

    let (st_get, _, _) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_eq!(st_get, StatusCode::NOT_FOUND);

    let (st_aud, _, b_aud) = env
        .send(req_json(
            "GET",
            &format!("/api/v1/plugins/{pid}/audit?limit=50"),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let (items, _) = assert_paged(st_aud, &b_aud);
    assert!(
        items.iter().any(|e| e["action"] == "uninstall"),
        "expected uninstall audit event after uninstall: {items:?}"
    );

    let (st_miss, _, b_miss) = env
        .send(req_json(
            "GET",
            "/api/v1/plugins/org.example.never-existed/audit",
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    assert_err(st_miss, &b_miss, StatusCode::NOT_FOUND, "plugin.missing");
}

#[path = "plugin_http_ops_tasks/round31.rs"]
mod round31;

mod live_save {
    use super::*;
    use serde_json::Value;

    const PID: &str = "org.example.live-save";
    const TASKS: &str = "/api/v1/plugins/org.example.live-save/tasks";
    const DISABLE: &str = "/api/v1/plugins/org.example.live-save/disable";

    async fn tasks(env: &HttpEnv) -> Vec<Value> {
        let (status, _, body) = env
            .send(req_json("GET", TASKS, Some(TOKEN), &[], None))
            .await;
        assert_paged(status, &body).0
    }

    fn expected(task: &Value) -> Value {
        json!({
            "task_id": task["id"],
            "binding_id": task["binding_id"],
            "definition_revision": task["definition_revision"],
        })
    }

    async fn install_enabled() -> (HttpEnv, i64) {
        let env = HttpEnv::new().await;
        env.enable_dev_mode().await;
        let pkg = build_task_package(PID, "1.0.0", 1, false);
        let installed = env.install_pkg(&pkg, json!([])).await;
        env.enable_plugin(PID, installed["revision"].as_i64().unwrap(), "en-live-save")
            .await;
        let rev = env.state.store().get_plugin(PID).unwrap().unwrap().revision;
        (env, rev)
    }

    #[tokio::test]
    async fn round31_live_save_stale_task_snapshot_cannot_disable() {
        let (env, plugin_rev) = install_enabled().await;
        let before = tasks(&env).await.remove(0);
        let expected_rev = format!("\"{}\"", before["definition_revision"]);
        let (status, _, body) = env.send(req_json(
            "POST",
            &format!("{TASKS}/sync/update"),
            Some(TOKEN),
            &[("if-match", &expected_rev), ("idempotency-key", "other-admin-task")],
            Some(json!({ "enabled": false, "schedule": { "interval_secs": 300 }, "config": { "action": "hold" } })),
        )).await;
        assert_ok(status, &body, StatusCode::ACCEPTED);
        let store = env.state.store();
        let concurrent = tasks(&env).await.remove(0);
        assert!(
            concurrent["definition_revision"].as_i64().unwrap()
                > before["definition_revision"].as_i64().unwrap()
        );
        assert_eq!(store.get_plugin(PID).unwrap().unwrap().revision, plugin_rev);
        let expected_plugin = format!("\"{plugin_rev}\"");
        let request = |body: Value| {
            req_json(
                "POST",
                DISABLE,
                Some(TOKEN),
                &[
                    ("if-match", &expected_plugin),
                    ("idempotency-key", "config-live-save"),
                ],
                Some(body),
            )
        };
        let (status, _, body) = env
            .send(request(json!({
                "reason": "config-live-save", "expected_tasks": [expected(&before)],
            })))
            .await;
        assert_err(
            status,
            &body,
            StatusCode::CONFLICT,
            "plugin.revision_conflict",
        );
        let still_current = store.get_plugin(PID).unwrap().unwrap();
        assert_eq!(
            still_current.lifecycle,
            store::plugins::PluginLifecycle::Enabled
        );
        assert_eq!(still_current.revision, plugin_rev);
        assert_eq!(tasks(&env).await.remove(0), concurrent);
    }

    #[tokio::test]
    async fn round31_live_save_requires_the_complete_binding_set_then_replays() {
        let (env, plugin_rev) = install_enabled().await;
        let plug_if_match = format!("\"{plugin_rev}\"");
        let binding = expected(&tasks(&env).await.remove(0));
        let mut replaced = binding.clone();
        replaced["binding_id"] = json!(Uuid::new_v4());
        for (key, bindings) in [
            ("missing", json!([])),
            ("replaced", json!([replaced])),
            ("duplicate", json!([binding.clone(), binding.clone()])),
        ] {
            let (status, _, body) = env
                .send(req_json(
                    "POST",
                    DISABLE,
                    Some(TOKEN),
                    &[("if-match", &plug_if_match), ("idempotency-key", key)],
                    Some(json!({ "expected_tasks": bindings })),
                ))
                .await;
            assert_err(
                status,
                &body,
                StatusCode::CONFLICT,
                "plugin.revision_conflict",
            );
        }
        let write = || {
            req_json(
                "POST",
                DISABLE,
                Some(TOKEN),
                &[
                    ("if-match", &plug_if_match),
                    ("idempotency-key", "complete"),
                ],
                Some(json!({ "reason": "config-live-save", "expected_tasks": [binding.clone()] })),
            )
        };
        let (status, _, first) = env.send(write()).await;
        let accepted = assert_ok(status, &first, StatusCode::ACCEPTED);
        assert_eq!(accepted["state"], "succeeded");
        let disabled = tasks(&env).await.remove(0);
        assert_eq!(disabled["enabled"], false);
        assert_eq!(
            disabled["definition_revision"].as_i64().unwrap(),
            binding["definition_revision"].as_i64().unwrap() + 1
        );
        let (status, _, replay) = env.send(write()).await;
        assert_eq!(
            assert_ok(status, &replay, StatusCode::ACCEPTED)["operation_id"],
            accepted["operation_id"]
        );
        assert_eq!(tasks(&env).await.remove(0), disabled);
    }

    #[tokio::test]
    async fn round31_live_save_config_receipt_proves_exact_task_revision_and_replays() {
        const CHECKIN: &str = "cm.checkin";
        const CONFIG: &str = "/api/v1/plugins/cm.checkin/config";
        let env = HttpEnv::new().await;
        plugin_http_support::plugins_fixture::install_cm_checkin(&env, false, false, false, false)
            .await;
        env.disable_plugin(
            CHECKIN,
            env.get_plugin_rev(CHECKIN).await,
            "disable-checkin-live-save",
        )
        .await;
        let store = env.state.store();
        let closed = store
            .get_plugin_task_binding(CHECKIN, "check-in")
            .unwrap()
            .unwrap();
        let (status, _, body) = env
            .send(req_json("GET", CONFIG, Some(TOKEN), &[], None))
            .await;
        let cfg = assert_ok(status, &body, StatusCode::OK);
        assert!(cfg.get("task_revision_change").is_none());
        let put_body = json!({
            "schema_revision": cfg["schema_revision"],
            "expected_tasks": cfg["tasks"],
            "values": { "interval_secs": 7200, "sites": [] }
        });
        let write = |revision: &Value, key: &str, tasks: &Value| {
            let mut body = put_body.clone();
            body["expected_tasks"] = tasks.clone();
            req_json(
                "PUT",
                CONFIG,
                Some(TOKEN),
                &[
                    ("if-match", &format!("\"{revision}\"")),
                    ("idempotency-key", key),
                ],
                Some(body),
            )
        };
        let (status, _, body) = env
            .send(write(&cfg["revision"], "live-save-interval", &cfg["tasks"]))
            .await;
        let saved = assert_ok(status, &body, StatusCode::OK);
        let after = store
            .get_plugin_task_binding(CHECKIN, "check-in")
            .unwrap()
            .unwrap();
        assert_eq!(
            saved["task_revision_change"],
            json!({
                "task_id": "check-in",
                "binding_id": after.binding_id,
                "previous_definition_revision": closed.definition_revision,
                "definition_revision": after.definition_revision,
            })
        );
        assert_eq!(after.definition_revision, closed.definition_revision + 1);
        assert_eq!(after.definition.interval_secs, Some(7200));
        let (status, _, body) = env
            .send(write(
                &saved["revision"],
                "live-save-identical-interval",
                &saved["tasks"],
            ))
            .await;
        assert!(
            assert_ok(status, &body, StatusCode::OK)
                .get("task_revision_change")
                .is_none()
        );
        let (status, _, replay) = env
            .send(write(&cfg["revision"], "live-save-interval", &cfg["tasks"]))
            .await;
        assert_eq!(assert_ok(status, &replay, StatusCode::OK), saved);
        assert_eq!(
            store
                .get_plugin_task_binding(CHECKIN, "check-in")
                .unwrap()
                .unwrap()
                .definition_revision,
            after.definition_revision
        );
    }

    #[tokio::test]
    async fn round31_live_save_restore_must_match_binding_and_plugin_generation() {
        let (env, _) = install_enabled().await;
        let before = tasks(&env).await.remove(0);
        let generation = env
            .state
            .store()
            .get_plugin(PID)
            .unwrap()
            .unwrap()
            .generation;
        let expected_rev = format!("\"{}\"", before["definition_revision"]);
        let write = |key: &str, binding_id: Value, expected_generation: i64| {
            req_json(
                "POST",
                &format!("{TASKS}/sync/update"),
                Some(TOKEN),
                &[("if-match", &expected_rev), ("idempotency-key", key)],
                Some(json!({
                    "enabled": true, "schedule": { "interval_secs": 300 }, "config": { "action": "restore" },
                    "restore_precondition": { "binding_id": binding_id, "generation": expected_generation },
                })),
            )
        };
        // Matching task ID and definition revision do not identify a recreated binding,
        // and even the same binding is not authority to mutate another activation.
        for (key, id, desired_generation) in [
            ("old-binding", json!(Uuid::new_v4()), generation),
            (
                "old-generation",
                before["binding_id"].clone(),
                generation - 1,
            ),
        ] {
            let (status, _, body) = env.send(write(key, id, desired_generation)).await;
            assert_err(
                status,
                &body,
                StatusCode::CONFLICT,
                "plugin.revision_conflict",
            );
            assert_eq!(tasks(&env).await.remove(0), before);
        }
        let restore = || write("restore", before["binding_id"].clone(), generation);
        let (status, _, body) = env.send(restore()).await;
        let accepted = assert_ok(status, &body, StatusCode::ACCEPTED);
        let after = tasks(&env).await.remove(0);
        assert_eq!(after["binding_id"], before["binding_id"]);
        assert_eq!(after["enabled"], true);
        assert_eq!(after["config"]["action"], "restore");
        assert_eq!(
            after["definition_revision"].as_i64().unwrap(),
            before["definition_revision"].as_i64().unwrap() + 1
        );
        let (status, _, body) = env.send(restore()).await;
        assert_eq!(
            assert_ok(status, &body, StatusCode::ACCEPTED)["operation_id"],
            accepted["operation_id"]
        );
        assert_eq!(tasks(&env).await.remove(0), after);
    }
}

#[tokio::test]
async fn plugin_metrics_counts_unknown_operations_beyond_the_first_global_page() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    const PID: &str = "org.example.metricsoverflow";
    const OTHER: &str = "org.example.metricsother";
    for plugin_id in [PID, OTHER] {
        let pkg = build_task_package(plugin_id, "1.0.0", 1, false);
        env.install_pkg(&pkg, json!([])).await;
    }
    let store = env.state.store();
    for (plugin_id, unknown_count) in [(PID, 201), (OTHER, 2)] {
        let revision = store.get_plugin(plugin_id).unwrap().unwrap().revision;
        for idx in 0..=unknown_count {
            let key = format!("metrics-fixture-{plugin_id}-{idx}");
            let op = store
                .accept_plugin_operation(&AcceptPluginOperation {
                    plugin_id: Some(plugin_id.into()),
                    subject: PluginSubject::User(admin_id()),
                    idempotency_key: key.clone(),
                    request: CanonicalPluginRequest {
                        method: "POST".into(),
                        path: format!("/plugins/{plugin_id}/commands"),
                        body_digest: [7u8; 32],
                    },
                    kind: "disable".into(),
                    expected_revision: Some(revision),
                    expected_generation: None,
                    cause: PluginCommandCause::root(key),
                })
                .unwrap()
                .operation;
            // Leave one ordinary queued command for each plugin; do not count it.
            if idx < unknown_count {
                let claim = store
                    .claim_plugin_command(op.operation_id, op.revision, None, 0, 1000)
                    .unwrap();
                store
                    .record_plugin_command_interruption(
                        op.operation_id,
                        claim.revision(),
                        None,
                        claim.attempt(),
                    )
                    .unwrap();
            }
        }
    }
    for (plugin_id, expected) in [(PID, 201), (OTHER, 2)] {
        let (status, _, body) = env
            .send(req_json(
                "GET",
                &format!("/api/v1/plugins/{plugin_id}/metrics"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await;
        let metrics = assert_ok(status, &body, StatusCode::OK);
        assert_eq!(metrics["unknown_operations"], expected, "{metrics}");
    }
}

mod round34 {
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
}
