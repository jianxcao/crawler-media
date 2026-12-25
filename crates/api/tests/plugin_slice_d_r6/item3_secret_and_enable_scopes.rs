use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::json;
use store::plugins::PluginLifecycle;

use crate::send_write;
use crate::support::plugin_http_support::{HttpEnv, assert_ok, pkg};

fn build_custom_schema_pkg(
    id: &str,
    version: &str,
    schema_json: &str,
    credential_bound: bool,
    comp_count: usize,
) -> Vec<u8> {
    let cred_line = if credential_bound {
        "credential_binding = \"invocation-site\"\n"
    } else {
        ""
    };
    let mut comps_toml = String::new();
    let mut entries: Vec<(String, &[u8])> = Vec::new();
    let task_schema = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{}}"#;
    for idx in 0..comp_count {
        let entry_path = format!("components/w{idx}.wasm");
        comps_toml.push_str(&format!(
            r#"
[[components]]
id = "worker-{idx}"
entry = "{entry_path}"
world = "crawler:plugin/task-plugin@1.0.0"
permissions = ["kv"]

[[components.tasks]]
id = "sync-{idx}"
input_schema = "schemas/task.schema.json"
[components.tasks.schedule]
kind = "interval"
seconds = 300
"#
        ));
        entries.push((entry_path, pkg::task_wasm()));
    }
    let manifest = format!(
        r#"manifest_version = 1
id = "{id}"
name = "R6 Custom Schema {version}"
version = "{version}"
api = "1.0.0"
license = "MIT"
authors = ["Test Author"]
description = "Config resource and enable TOCTOU test"
config_schema = "schemas/config.schema.json"
state_schema = 1
{cred_line}{comps_toml}"#
    );
    let mut zip_refs: Vec<(&str, &[u8])> = vec![
        ("plugin.toml", manifest.as_bytes()),
        ("schemas/config.schema.json", schema_json.as_bytes()),
        ("schemas/task.schema.json", task_schema.as_bytes()),
    ];
    for (p, b) in &entries {
        zip_refs.push((p.as_str(), *b));
    }
    pkg::build_stored_zip(&zip_refs)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slice_d_r6_item3d_enable_plugin_checks_object_grants_and_rechecks_config_in_finalize_tx() {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let store = env.state.store();
    let site_del = env.insert_site("R6-EnDelSite");
    let dl_race = env.insert_downloader("R6-EnRaceDl");

    let obj_schema = r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": "object",
  "additionalProperties": false,
  "required": ["site_id", "downloader_id"],
  "properties": {
    "site_id": { "type": "string", "x-ui": { "widget": "site" } },
    "downloader_id": { "type": "string", "x-ui": { "widget": "downloader" } }
  }
}"#;
    let srev = plugin_package::validate_config_schema(&serde_json::from_str(obj_schema).unwrap())
        .unwrap()
        .schema_revision()
        .to_string();

    let pid = "org.example.r6-en-toctou";
    let zip = build_custom_schema_pkg(pid, "1.0.0", obj_schema, true, 6);
    let rev0 = env.install_pkg(&zip, json!([])).await["revision"]
        .as_i64()
        .unwrap();

    let (st_cfg, b_cfg) = send_write(
        &env,
        "PUT",
        format!("/api/v1/plugins/{pid}/config"),
        rev0,
        "r6-en-cfg1",
        json!({
            "schema_revision": srev,
            "expected_tasks": env.config_task_revisions(pid).await,
            "values": { "site_id": site_del, "downloader_id": dl_race },
        }),
    )
    .await;
    let rev1 = assert_ok(st_cfg, &b_cfg, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();

    // 1. Delete referenced downloader BEFORE `enable_plugin`: pre-check must reject!
    let dl_pre = env.insert_downloader("R6-PreDelDl");
    let (st_cfg2, b_cfg2) = send_write(
        &env,
        "PUT",
        format!("/api/v1/plugins/{pid}/config"),
        rev1,
        "r6-en-cfg2",
        json!({
            "schema_revision": srev,
            "expected_tasks": env.config_task_revisions(pid).await,
            "values": { "site_id": site_del, "downloader_id": dl_pre },
        }),
    )
    .await;
    let rev2 = assert_ok(st_cfg2, &b_cfg2, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();
    store.delete_downloader(dl_pre).unwrap();

    let (st_en1, b_en1) = send_write(
        &env,
        "POST",
        format!("/api/v1/plugins/{pid}/enable"),
        rev2,
        "r6-en-predel",
        json!({}),
    )
    .await;
    let op1 = assert_ok(st_en1, &b_en1, StatusCode::ACCEPTED);
    assert_eq!(op1["state"], "failed", "op1={op1}");
    assert_eq!(
        store.get_plugin(pid).unwrap().unwrap().lifecycle,
        PluginLifecycle::Disabled
    );

    assert_enable_in_tx_resource_removal_race(&env, pid, &srev, site_del, dl_race).await;
}

async fn assert_enable_in_tx_resource_removal_race(
    env: &HttpEnv,
    pid: &str,
    srev: &str,
    site_del: domain::SiteId,
    dl_race: domain::DownloaderId,
) {
    let store = env.state.store();
    let cur_rev = env.get_plugin_rev(pid).await;
    let (st_cfg3, b_cfg3) = send_write(
        env,
        "PUT",
        format!("/api/v1/plugins/{pid}/config"),
        cur_rev,
        "r6-en-cfg3",
        json!({
            "schema_revision": srev,
            "expected_tasks": env.config_task_revisions(pid).await,
            "values": { "site_id": site_del, "downloader_id": dl_race },
        }),
    )
    .await;
    let rev3 = assert_ok(st_cfg3, &b_cfg3, StatusCode::OK)["revision"]
        .as_i64()
        .unwrap();

    let pid_bg = pid.to_string();
    let store_bg = store.clone();
    let rotator = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if store_bg
                .get_plugin(&pid_bg)
                .unwrap()
                .is_some_and(|p| p.lifecycle == PluginLifecycle::Enabling)
            {
                std::thread::sleep(Duration::from_millis(5));
                store_bg.delete_downloader(dl_race).unwrap();
                return;
            }
            std::thread::sleep(Duration::from_micros(300));
        }
        panic!("plugin never entered Enabling");
    });

    let (st_en2, b_en2) = send_write(
        env,
        "POST",
        format!("/api/v1/plugins/{pid}/enable"),
        rev3,
        "r6-en-race-remove",
        json!({}),
    )
    .await;
    rotator.join().unwrap();
    let op2 = assert_ok(st_en2, &b_en2, StatusCode::ACCEPTED);
    assert_eq!(op2["state"], "failed", "op2={op2}");
    assert_eq!(op2["phase"], "scope-invalid");
    assert_eq!(
        store.get_plugin(pid).unwrap().unwrap().lifecycle,
        PluginLifecycle::Disabled
    );
}
