use super::*;
#[tokio::test]
async fn review_efae_starting_must_time_out() {
    let (_pkg, bin_sha, platform) = build_process_fixture_package();
    let env = TestEnv::new().await;
    let store = env.state.store();
    let data_dir = store.data_dir();
    let binary = data_dir.join("health-fixture");
    std::fs::copy(fixture_binary_path(), &binary).unwrap();
    let spec = api::plugins::process::ProcessPluginSpec {
        plugin_id: PLUGIN_ID.into(),
        version: "0.1.0".into(),
        generation: 1,
        package_hash: "a".repeat(64),
        binary_path: binary,
        binary_sha256: bin_sha,
        platform: platform.into(),
        host_data_dir: data_dir.to_path_buf(),
        plugin_data_dir: plugin_data_dir(data_dir, PLUGIN_ID),
        socket_path: compute_socket_path(data_dir, PLUGIN_ID),
        config_json: "{}".into(),
        libraries_json: "[]".into(),
        writable_dirs_json: "{}".into(),
        startup_timeout: Duration::from_secs(1),
        graceful_shutdown_timeout: Duration::from_secs(5),
        health_path: "/healthz".into(),
        max_restart_attempts: 1,
        log_dir: api::plugins::process::plugin_log_dir(data_dir),
        log_level: "info".into(),
    };

    std::fs::create_dir_all(&spec.plugin_data_dir).unwrap();
    std::fs::write(spec.plugin_data_dir.join("review-starting"), b"1").unwrap();
    let sup = env.state.plugins().process_supervisor().clone();
    sup.start_plugin(spec, true, true, Arc::new(|| Ok("[]".into())))
        .await
        .unwrap();
    let _ = sup.wait_ready(PLUGIN_ID, Duration::from_secs(4)).await;
    let st = sup.status(PLUGIN_ID);
    sup.stop_all().await;
    assert_eq!(st.state, ProcessPluginState::Degraded, "{st:?}");
    assert!(st.pid.is_none());
}

fn assert_process_preview(p: &Value, sha: &str, platform: &str) {
    assert_eq!(p["runtime"], "process");
    let info = &p["process_preview"];
    assert_eq!(info["platform"], platform);
    assert_eq!(info["binary_sha256"], sha);
    assert_eq!(info["writable_dir_slots"], json!([]));
    assert!(
        info["public_routes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["path"] == "/play/*"
                && r["method"] == "GET"
                && r["allow_external_redirect"] == true)
    );
}

#[tokio::test]
async fn review_efae_process_preview_install() {
    let env = TestEnv::new().await;
    let (pkg, sha, platform) = build_process_fixture_package();
    let uid = env.upload_package(&pkg).await;
    let (status, body) = env
        .post_json(
            "/api/v1/plugin-installations/prepare",
            "\"0\"",
            "preview",
            json!({ "upload_id": uid }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_process_preview(&body["data"]["result"], &sha, platform);
}

#[tokio::test]
async fn review_efae_process_preview_upgrade() {
    let env = TestEnv::new().await;
    let (old, _, _) = build_process_fixture_package();
    let (new, sha, platform) = build_process_fixture_package_version("0.2.0");
    let installed = env.install_fixture(&old).await;
    let rev = installed["revision"].as_i64().unwrap();
    let uid = env.upload_package(&new).await;
    let (status, body) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "preview-upgrade",
            json!({"upload_id": uid,"version":"0.2.0",
        "state_policy":"reset", "target_config":{"use_schema_defaults":true}}),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let prep = &body["data"]["result"];
    assert_eq!(
        prep["state_diff"]["reset_preview"]["removes_private_data"],
        true
    );
    assert_process_preview(prep, &sha, platform);
}

#[tokio::test]
async fn review_efae_starting_timeout_cleans_own_socket() {
    let (_pkg, bin_sha, platform) = build_process_fixture_package();
    let env = TestEnv::new().await;
    let store = env.state.store();
    let data_dir = store.data_dir();
    let binary = data_dir.join("health-fixture-clean");
    std::fs::copy(fixture_binary_path(), &binary).unwrap();
    let socket_path = compute_socket_path(data_dir, PLUGIN_ID);
    let spec = api::plugins::process::ProcessPluginSpec {
        plugin_id: PLUGIN_ID.into(),
        version: "0.1.0".into(),
        generation: 1,
        package_hash: "b".repeat(64),
        binary_path: binary,
        binary_sha256: bin_sha,
        platform: platform.into(),
        host_data_dir: data_dir.to_path_buf(),
        plugin_data_dir: plugin_data_dir(data_dir, PLUGIN_ID),
        socket_path: socket_path.clone(),
        config_json: "{}".into(),
        libraries_json: "[]".into(),
        writable_dirs_json: "{}".into(),
        startup_timeout: Duration::from_secs(1),
        graceful_shutdown_timeout: Duration::from_secs(5),
        health_path: "/healthz".into(),
        max_restart_attempts: 1,
        log_dir: api::plugins::process::plugin_log_dir(data_dir),
        log_level: "info".into(),
    };
    std::fs::create_dir_all(&spec.plugin_data_dir).unwrap();
    std::fs::write(spec.plugin_data_dir.join("review-starting"), b"1").unwrap();
    let sup = env.state.plugins().process_supervisor().clone();
    sup.start_plugin(spec, true, true, Arc::new(|| Ok("[]".into())))
        .await
        .unwrap();
    let _ = sup.wait_ready(PLUGIN_ID, Duration::from_secs(4)).await;
    let st = sup.status(PLUGIN_ID);
    assert_eq!(st.state, ProcessPluginState::Degraded, "{st:?}");
    sup.stop_all().await;
    assert!(
        !socket_path.exists(),
        "timed-out starting child socket must be cleaned up: {}",
        socket_path.display()
    );
}
