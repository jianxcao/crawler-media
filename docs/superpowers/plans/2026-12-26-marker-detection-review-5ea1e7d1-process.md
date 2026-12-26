# 进程插件私有目录清理与异常恢复 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 阻止已提交的重置被取消为无副作用，也阻止注册表错误让已切换的插件继续使用旧私有数据。

**Architecture:** 把独立重置与切包共用的清理意图保存于 App 库。取消、失败结算和启动恢复统一查询该记录，文件清理和注册表同步各自核验完成条件。

**Tech Stack:** Rust 2024、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/adr/0014-process-plugin-runtime.md`](../../../docs/adr/0014-process-plugin-runtime.md)、[`docs/plugins/process-plugins.md`](../../../docs/plugins/process-plugins.md)。

## Global Constraints

- 基线 `origin/main@92eab65f`，目标 `feat/marker-detection@5ea1e7d1`。以下为待实施方案。项目尚未上线，直接修改初始定义和所有调用点，不做升级迁移或兼容层。
- 读走对应读池。每库唯一 writer，写事务内复核准入和版本，禁止嵌套 writer、跨库原子性假设及持锁跨异步等待、网络或文件 IO。
- 插件不使用密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查和 Site 凭据隔离。
- 媒体信息 worker 和远程读并发默认各 1，可调 1–8。间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 使用本机夹具。普通测试最多同时执行两组，须支持本机进程和回环监听。下列测试仅在独立副本中运行，未更改仓库测试文件。

## Review Focus

1. 私有目录忙且托管状态已经清空，取消必须返回冲突。
2. 重启后以原操作 ID 和插件代次继续清理，不重复删除托管状态。
3. 切包后站点配置冲突，已写入的待清理意图必须保留。
4. 目录已经清空但结果提交失败时，再次恢复应能幂等完成。
5. 代次或包发生变化后，旧操作不得清理新插件的文件。

---

## 复现准备

- [ ] 在仓库根目录提取附录测试并加入 [`crates/api/tests/process_plugin_supervisor.rs`](../../../crates/api/tests/process_plugin_supervisor.rs)。只执行一次。审查时以当前提交的 Cargo 产物编译独立 `rustc --test` 入口，两轮都在下文的行为断言失败。实施时使用已登记的 Cargo 入口。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-5ea1e7d1-process.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 独立状态重置已清空 KV 后仍可取消

**Files:** [`crates/api/src/plugins/state_reset_ops.rs:417`](../../../crates/api/src/plugins/state_reset_ops.rs#L417)、[`crates/api/src/plugins/state_reset_ops.rs:524`](../../../crates/api/src/plugins/state_reset_ops.rs#L524)、[`crates/api/src/plugins/state_reset_ops.rs:552`](../../../crates/api/src/plugins/state_reset_ops.rs#L552)、[`crates/store/src/plugins/staged_operations.rs:466`](../../../crates/store/src/plugins/staged_operations.rs#L466)、[`crates/api/src/plugins/recovery.rs:62`](../../../crates/api/src/plugins/recovery.rs#L62)、[`crates/api/src/plugins/recovery.rs:260`](../../../crates/api/src/plugins/recovery.rs#L260)、[`crates/store/src/schema/v1/app.sql:27`](../../../crates/store/src/schema/v1/app.sql#L27)。测试见 [`crates/api/tests/process_plugin_supervisor.rs`](../../../crates/api/tests/process_plugin_supervisor.rs)。

**Interfaces:** 将 `PendingSwitchPurge` 泛化为 `PendingPrivatePurge`，沿用 operation_id、plugin_id、generation、package_hash，增加操作类型区分独立重置、升级和回滚。将 `has_pending_switch_purge` 同步调整为 `has_pending_private_purge(operation_id: uuid::Uuid) -> Result<bool, StoreError>`。

**实测**　预置一条 KV 和 state.db，持有独占目录锁并执行已授权的全量重置。接口返回 409，KV 已从 1 变为 0。按最新 revision 取消却返回 202。释放占用后执行启动恢复，操作变成 cancelled，旧 state.db 仍在。现有保护只查询切包清理记录。

- [ ] 确认附录中的 `review_5ea_cancel_reset` 已加入上述测试模块。执行下列命令，预期命中 1 个测试，并在上文所述断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_5ea_cancel_reset --test-threads=4
```

- [ ] 在 `finalize_state_reset_in_app` 的全量清理分支中，同一 App 事务保存清理意图、已删除的 KV/blob 计数和操作阶段。只重置指定 Site 或仅重置托管状态时不登记目录清理。更新初始表定义、类型导出和调用方。
- [ ] 在 `cancel_plugin_operation_admin` 校验 revision 后、修改 phase 和 claim 之前查持久记录。存在待清理意图时返回 409，保留 active_operation_id。采用同一规则保护 resuming。切换前可安全取消的请求仍遵循现有契约。
- [ ] 启动恢复和运行时 reconcile 优先处理持久意图，独立重置调用 `recover_staged_state_reset_purge`。复核插件仍停用、代次、包和操作绑定一致后，在 writer 外取得目录独占权执行删除。清理失败保留可恢复状态，清理成功后在同一短事务内写结果、移除意图并解除限制。
- [ ] 补测审查重点 1、2、4、5。除附录用例外，在恢复期间重复请求取消、重复重放同一幂等键、删完目录后注入结算失败、以新代次接管。确认 KV 删除数量稳定，成功后目录为空，不能误删新代次文件。
- [ ] 复跑本节测试，确认命中 1 项并通过。再跑下方对照，单独核查本任务的实现和测试差异。按任务暂存，避免把下一任务仍失败的测试带入提交。

### Task 2 · P1 · 注册表同步失败使切包后的清理永久丢失

**Files:** [`crates/api/src/plugins/upgrade_switch_exec.rs:121`](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L121)、[`crates/api/src/plugins/upgrade_switch_exec.rs:318`](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L318)、[`crates/api/src/plugins/upgrade_switch.rs:165`](../../../crates/api/src/plugins/upgrade_switch.rs#L165)、[`crates/api/src/plugins/registry_sync.rs:422`](../../../crates/api/src/plugins/registry_sync.rs#L422)、[`crates/api/src/plugins/op_settlement.rs:225`](../../../crates/api/src/plugins/op_settlement.rs#L225)、[`crates/store/src/plugins/staged_operations.rs:384`](../../../crates/store/src/plugins/staged_operations.rs#L384)、[`crates/api/src/plugins/recovery.rs:606`](../../../crates/api/src/plugins/recovery.rs#L606)、[`crates/api/src/plugins/uninstall_purge.rs:251`](../../../crates/api/src/plugins/uninstall_purge.rs#L251)。测试见 [`crates/api/tests/process_plugin_supervisor.rs`](../../../crates/api/tests/process_plugin_supervisor.rs)。

**Interfaces:** 沿用 `finalize_switched_operation` 和 `finalize_recovered_switch_purge`。复用任务 1 的持久清理查询。新增专用的事务内清理完成入口，通用 `complete_staged_plugin_operation` 不得无条件清除待办记录。

**实测**　在准备完成后让两个本地站点 YAML 使用相同 ID。执行全量重置切包得到 409 和 `plugin.registry_error`，实际插件已从 0.1.0 切到 0.2.0。操作变为 Failed、phase 为 upgrade-failed、活动绑定已解除。移除冲突并启动恢复，旧 state.db 仍在。终态操作不会被恢复流程认领。

- [ ] 确认附录中的 `review_5ea_registry_failure` 已加入上述测试模块。执行下列命令，预期命中 1 个测试，并在上文所述断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_5ea_registry_failure --test-threads=4
```

- [ ] 将清理完成条件与注册表刷新结果分开。切包事务完成后先关闭旧分派并驱逐缓存。只要有待清理记录，注册表故障就不能进入通用终态失败结算。保留错误明细和下一次可恢复机会，不能仅将某个错误码列为瞬态。
- [ ] 在 App 层对 `settle_failed_staged_operation_mode` 和通用终结入口加条件保护。有待清理记录时禁止自动释放插件绑定。只有专用清理完成事务核实 claim、代次、包和结果后才能消费待办。明确代次不符时的人工处理状态，禁止按路径直接重删。
- [ ] 前台与恢复流程共用清理顺序。允许先清理后重试注册表同步，持久记录应能区分目录已清理和注册表仍需同步，后一阶段失败不能重复清空新创建的目录。两步均完成后才发布最终成功和可启用状态。日志保留 operation_id、插件 ID 和阶段。
- [ ] 补测审查重点 3、4、5。让注册表连续失败两次并重启，随后修复 YAML。要么切包前拒绝且完整保留原状态，要么新包最终生效、旧私有文件被清除并正常结算。另测无清理的 preserve 和限定 Site 重置，确保旧目录仍在。
- [ ] 复跑本节测试，确认命中 1 项并通过。再跑下方对照，单独核查本任务的实现和测试差异。按任务暂存，避免把下一任务仍失败的测试带入提交。

## 验收

- [ ] 运行对照并核对实际测试名和数量，新增回归与原有行为都要通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test api_suite_1 -- process_plugin_supervisor:: plugin_p1c_recovery:: plugin_slice_d_r9:: plugin_http_ops_tasks:: --test-threads=4
```

- [ ] 所有修复方案实施完毕后统一执行以下检查，全量套件只跑一次。通过后在当前分支分任务提交业务代码和测试，开发方案仅保留本地，不提交、不推送。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

## 附录 · 复现测试

<details>
<summary>展开仅含测试的补丁</summary>

```diff
diff --git a/crates/api/tests/process_plugin_supervisor.rs b/crates/api/tests/process_plugin_supervisor.rs
--- a/crates/api/tests/process_plugin_supervisor.rs
+++ b/crates/api/tests/process_plugin_supervisor.rs
@@ -1799,3 +1799,186 @@
     let upg = ops.items.iter().find(|o| o.kind == "upgrade").unwrap();
     assert_eq!(upg.state, store::plugins::PluginOperationState::Failed);
 }
+
+#[tokio::test]
+async fn review_5ea_cancel_reset() {
+    let env = TestEnv::new().await;
+    let (pkg, _, _) = build_process_fixture_package();
+    let installed = env.install_fixture(&pkg).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(&dir).unwrap();
+    let sentinel = dir.join("state.db");
+    std::fs::write(&sentinel, b"owned").unwrap();
+    {
+        let db = rusqlite::Connection::open(env.state.store().data_dir().join("app.db")).unwrap();
+        db.execute(
+            "INSERT INTO plugin_kv (plugin_id, security_scope, key, revision, value) VALUES (?1, ?2, 'k1', 1, ?3)",
+            rusqlite::params![PLUGIN_ID, r#""Global""#, b"v1".as_slice()],
+        ).unwrap();
+    }
+    assert_eq!(
+        env.state
+            .store()
+            .preview_plugin_state_reset(PLUGIN_ID, None)
+            .unwrap()
+            .kv_entries,
+        1
+    );
+    let lock_path =
+        api::plugins::process::plugin_lock_path(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
+    let owner = std::fs::File::create(&lock_path).unwrap();
+    owner.try_lock().unwrap();
+    let url = format!("/api/v1/plugins/{PLUGIN_ID}/state/reset");
+    let mut request = json!({"security_scopes":[],"remove_private_data":true});
+    let (st, prep) = env
+        .post_json(
+            &format!("{url}/prepare"),
+            "\"0\"",
+            "df-prepare",
+            request.clone(),
+        )
+        .await;
+    assert_eq!(st, StatusCode::OK, "{prep}");
+    request["reauth_token"] = json!(env.reauth("plugin:state-reset").await);
+    request["consent_token"] = prep["data"]["consent_token"].clone();
+    let (status, body) = env
+        .post_json(&url, &format!("\"{rev}\""), "df-reset", request)
+        .await;
+    assert_eq!(status, StatusCode::CONFLICT, "{body}");
+    assert!(sentinel.exists());
+    assert_eq!(
+        env.state
+            .store()
+            .preview_plugin_state_reset(PLUGIN_ID, None)
+            .unwrap()
+            .kv_entries,
+        0
+    );
+    let store = env.state.store();
+    let id = store
+        .get_plugin(PLUGIN_ID)
+        .unwrap()
+        .unwrap()
+        .active_operation_id
+        .unwrap();
+    let op_path = format!("/api/v1/plugin-operations/{id}");
+    let (st, view) = env.get_json(&op_path).await;
+    assert_eq!(st, StatusCode::OK, "{view}");
+    let current_rev = view["data"]["revision"].as_i64().unwrap();
+    let (cancel_st, cancel) = env
+        .post_json(
+            &format!("{op_path}/cancel"),
+            &format!("\"{current_rev}\""),
+            "cancel-after-reset",
+            json!({"reason":"stop"}),
+        )
+        .await;
+    drop(owner);
+    api::plugins::recover_startup(&env.state).unwrap();
+    let (_, after) = env.get_json(&op_path).await;
+    assert_eq!(
+        (
+            cancel_st,
+            sentinel.exists(),
+            after["data"]["state"].as_str()
+        ),
+        (StatusCode::CONFLICT, false, Some("succeeded")),
+        "cancel={cancel}, after={after}"
+    );
+}
+
+#[tokio::test]
+async fn review_5ea_registry_failure() {
+    let mut env = TestEnv::new().await;
+    let overlay_dir = env._dir.path().join("overlay");
+    std::fs::create_dir_all(&overlay_dir).unwrap();
+    std::fs::write(
+        overlay_dir.join("overlay-startup.yaml"),
+        "id: overlay-startup\nframework: nexusphp\nrender: false\nsearch:\n  path: /torrents.php\n  query_param: search\nlist:\n  item: tr.torrent\nfields:\n  title:\n    selector: a.name\n  enclosure:\n    selector: a.download\n    attr: href\n  detail:\n    selector: a.name\n    attr: href\n  size:\n    selector: td.size\n  seeders:\n    selector: td.seeders\n  leechers:\n    selector: td.leechers\n  snatched:\n    selector: td.snatched\n  upload_time:\n    selector: td.time\n  category:\n    selector: td.cat\n  free:\n    selector: img.free\n  hr:\n    selector: img.hr\n",
+    )
+    .unwrap();
+    env.state = env.state.clone().with_indexer_overlay_dir(&overlay_dir);
+    env.app = router(env.state.clone());
+    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
+    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
+    let installed = env.install_fixture(&pkg_v1).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
+    std::fs::create_dir_all(&dir).unwrap();
+    let sentinel = dir.join("state.db");
+    std::fs::write(&sentinel, b"old").unwrap();
+
+    let uid = env.upload_package(&pkg_v2).await;
+    let (sp, bp) = env
+        .post_json(
+            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
+            &format!("\"{rev}\""),
+            "upg-reset-prep",
+            json!({
+                "upload_id": uid,
+                "version": "0.2.0",
+                "state_policy": "reset",
+                "target_config": { "use_schema_defaults": true },
+            }),
+        )
+        .await;
+    assert_eq!(sp, StatusCode::ACCEPTED, "{bp}");
+    let prep = &bp["data"]["result"];
+    let reauth = env.reauth("plugin:upgrade").await;
+    let exec_body = json!({
+        "preparation_id": prep["preparation_id"],
+        "consent_token": prep["consent_token"],
+        "grants": [],
+        "state_policy": "reset",
+        "target_config_digest": prep["target_config_digest"],
+        "reauth_token": reauth,
+    });
+    let url = format!("/api/v1/plugins/{PLUGIN_ID}/upgrade");
+    let send = || {
+        env.send(
+            Request::post(&url)
+                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+                .header("if-match", format!("\"{rev}\""))
+                .header("idempotency-key", "upg-reset-idem-1")
+                .header("content-type", "application/json")
+                .body(Body::from(exec_body.to_string()))
+                .unwrap(),
+        )
+    };
+    let extra = overlay_dir.join("duplicate.yaml");
+    std::fs::copy(overlay_dir.join("overlay-startup.yaml"), &extra).unwrap();
+    let (first, err) = send().await;
+    let store = env.state.store();
+    let before = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
+    let ops = store
+        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
+        .unwrap();
+    let op = ops.items.iter().find(|o| o.kind == "upgrade").unwrap();
+    let ver = store
+        .get_plugin_version(PLUGIN_ID, &before.package_hash)
+        .unwrap()
+        .unwrap();
+    eprintln!(
+        "http={first}, api_code={}, version={}, state={:?}, phase={}, active={:?}",
+        err["error"]["code"], ver.version, op.state, op.phase, before.active_operation_id
+    );
+    std::fs::remove_file(extra).unwrap();
+    api::plugins::recover_startup(&env.state).unwrap();
+    let plugin = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
+    let version = store
+        .get_plugin_version(PLUGIN_ID, &plugin.package_hash)
+        .unwrap()
+        .unwrap();
+    if version.version == "0.2.0" {
+        assert!(
+            !sentinel.exists(),
+            "package switched but old private data survived recovery"
+        );
+    } else {
+        assert_eq!(version.version, "0.1.0");
+        assert!(sentinel.exists());
+    }
+}
```

</details>
