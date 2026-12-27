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

fn review048a_foreign_fixture(version: &str) -> (Vec<u8>, String, &'static str) {
    let platform = if current_host_platform() == Some("linux-arm64") {
        "darwin-arm64"
    } else {
        "linux-arm64"
    };
    let bin_path = fixture_binary_path();
    let bin_bytes = std::fs::read(&bin_path).unwrap_or_else(|e| {
        panic!(
            "build sdk process-fixture first ({}): {e}",
            bin_path.display()
        )
    });
    let bin_sha = sha256_hex(&bin_bytes);
    let bin_entry = format!("bin/process-fixture-{platform}");
    let manifest = format!(
        r#"manifest_version = 1
id = "{PLUGIN_ID}"
name = "Process Fixture"
version = "{version}"
api = "1.0.0"
runtime = "process"
license = "MIT"
authors = ["Test"]
description = "Fixture"
config_schema = "schemas/config.schema.json"
state_schema = 1

[process]
health_path = "/healthz"
startup_timeout_secs = 15
drain_timeout_secs = 5
max_restart_attempts = 5

[process.binaries.{platform}]
path = "{bin_entry}"
sha256 = "{bin_sha}"

[[components]]
id = "main"
entry = "process"
world = "process-plugin"
permissions = [
  "library:read",
  "events:transfer.completed",
  "command:library.replace-with-strm",
  "endpoints",
  "endpoints:public",
  "endpoints:external-redirect",
]

[[components.events]]
id = "transfer.completed"

[[components.endpoints]]
id = "echo"
method = "ANY"
path = "/admin/*"
auth = "user"
input_schema = "{{}}"
capabilities = []

[[components.endpoints]]
id = "play"
method = "GET"
path = "/play/*"
auth = "public"
allow_external_redirect = true
streaming = true
input_schema = "{{}}"
capabilities = []
"#
    );
    let cfg_schema = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#;
    let entries = BTreeMap::from([
        ("plugin.toml".into(), manifest.into_bytes()),
        (
            "schemas/config.schema.json".into(),
            cfg_schema.as_bytes().to_vec(),
        ),
        (bin_entry, bin_bytes),
    ]);
    let zip = build_deterministic_cmplugin_zip(&entries).expect("build zip");
    (zip, bin_sha, platform)
}

#[tokio::test]
async fn review048a_foreign_install() {
    let env = TestEnv::new().await;
    let (pkg, _, _) = review048a_foreign_fixture("0.1.0");
    let uid = env.upload_package(&pkg).await;
    let (status, body) = env
        .post_json(
            "/api/v1/plugin-installations/prepare",
            "\"0\"",
            "preview",
            json!({ "upload_id": uid }),
        )
        .await;
    assert!(
        status.is_client_error(),
        "status={status} result={}",
        body["data"]["result"]["process_preview"]
    );
}

#[tokio::test]
async fn review048a_foreign_upgrade() {
    let env = TestEnv::new().await;
    let (old, _, _) = build_process_fixture_package();
    let (new, _, _) = review048a_foreign_fixture("0.2.0");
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
    assert!(
        status.is_client_error(),
        "status={status} result={}",
        body["data"]["result"]["process_preview"]
    );
}

#[tokio::test]
async fn review048a_foreign_live() {
    let env = TestEnv::new().await;
    enable_for_review(&env).await;
    let sup = env.state.plugins().process_supervisor().clone();
    let before = sup.status(PLUGIN_ID).pid.unwrap();
    let (pkg_v2, _, _) = review048a_foreign_fixture("0.2.0");
    let (_, detail) = env.get_json(&format!("/api/v1/plugins/{PLUGIN_ID}")).await;
    let rev = detail["data"]["revision"].as_i64().unwrap();
    let uid = env.upload_package(&pkg_v2).await;
    let (sp, bp) = env
        .post_json(
            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
            &format!("\"{rev}\""),
            "upg-reset-prep",
            json!({
                "upload_id": uid,
                "version": "0.2.0",
                "state_policy": "reset",
                "target_config": { "use_schema_defaults": true },
            }),
        )
        .await;
    if sp.is_client_error() {
        let after = sup.status(PLUGIN_ID).pid;
        sup.stop_all().await;
        assert_eq!(after, Some(before));
        return;
    }
    assert_eq!(sp, StatusCode::ACCEPTED);
    let prep = &bp["data"]["result"];
    let reauth = env.reauth("plugin:upgrade").await;
    let exec_body = json!({
        "preparation_id": prep["preparation_id"],
        "consent_token": prep["consent_token"],
        "grants": [],
        "state_policy": "reset",
        "target_config_digest": prep["target_config_digest"],
        "reauth_token": reauth,
    });
    let url = format!("/api/v1/plugins/{PLUGIN_ID}/upgrade");
    let send = || {
        env.send(
            Request::post(&url)
                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
                .header("if-match", format!("\"{rev}\""))
                .header("idempotency-key", "upg-reset-idem-1")
                .header("content-type", "application/json")
                .body(Body::from(exec_body.to_string()))
                .unwrap(),
        )
    };
    let (first, err) = send().await;

    let after = sup.status(PLUGIN_ID).pid;
    let state = env
        .state
        .store()
        .get_plugin(PLUGIN_ID)
        .unwrap()
        .unwrap()
        .lifecycle;
    sup.stop_all().await;
    eprintln!("switch={first} error={} state={state:?}", err["error"]);
    assert_eq!(after, Some(before));
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review048a_host_exit() {
    use api::plugins::process::{ProcessPluginSpec, ProcessSupervisor};
    let key = "CM_048A_EPHEMERAL_CHILD_ROOT";
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let role = std::env::var_os(key);
    let base = role
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| tmp.path().to_owned());
    let binary = base.join("ephemeral-test");
    let private = plugin_data_dir(&base, PLUGIN_ID);
    let old = private.join("old-started");
    let new = private.join("new-started");
    let overlap = private.join("overlap");
    let script = br#"#!/bin/sh
if [ -f old-started ]; then
    echo "$$" > new-started
    /bin/sleep 2
    exit 0
fi
echo "$$" > old-started
i=0
while [ "$i" -lt 80 ]; do
    if [ -f new-started ]; then
        echo "$$" > overlap
        exit 0
    fi
    /bin/sleep 0.05
    i=$((i+1))
done
"#;
    if role.is_none() {
        std::fs::write(&binary, script).unwrap();
        let me = std::env::current_exe().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let status = std::process::Command::new(me)
            .args(["--exact", &name, "--test-threads=1", "--nocapture"])
            .env(key, &base)
            .status()
            .unwrap();
        assert!(status.success() && old.is_file());
        assert!(!new.exists());
    }
    let sup = ProcessSupervisor::new();
    let spec = ProcessPluginSpec {
        plugin_id: PLUGIN_ID.into(),
        version: "0.1.0".into(),
        generation: 1,
        package_hash: "b".repeat(64),
        binary_path: binary,
        binary_sha256: sha256_hex(script),
        platform: current_host_platform().unwrap().into(),
        host_data_dir: base.clone(),
        plugin_data_dir: private.clone(),
        socket_path: compute_socket_path(&base, PLUGIN_ID),
        config_json: "{}".into(),
        libraries_json: "[]".into(),
        writable_dirs_json: "{}".into(),
        startup_timeout: Duration::from_secs(10),
        graceful_shutdown_timeout: Duration::from_secs(1),
        health_path: "/healthz".into(),
        max_restart_attempts: 1,
        log_dir: api::plugins::process::plugin_log_dir(&base),
        log_level: "info".into(),
    };
    sup.start_plugin(spec, true, true, Arc::new(|| Ok("[]".into())))
        .await
        .unwrap();
    let wanted = if role.is_some() { &old } else { &new };
    tokio::time::timeout(Duration::from_secs(9), async {
        while !wanted.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    if role.is_some() {
        drop(tmp);
        std::process::exit(0);
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    sup.stop_all().await;
    let first = std::fs::read_to_string(&old).unwrap();
    let second = std::fs::read_to_string(&new).unwrap();
    let late = std::fs::read_to_string(&overlap).ok();
    eprintln!("first={first:?} second={second:?} late={late:?}");
    assert_ne!(first, second);
    assert!(late.is_none(), "first process wrote after takeover");
}
