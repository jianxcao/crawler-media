# 进程插件重置范围与清理恢复 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让管理员确认的重置范围与实际删除范围一致，避免取消或重启掩盖未完成的目录清理。

**Architecture:** 对插件管理 API 的现有切包操作统一判定重置范围。将文件清理意图与执行结果分开保存，通过 App 事务和插件代次约束恢复顺序。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、Cargo 集成测试。

**Spec:** [0014-process-plugin-runtime.md](../../../docs/adr/0014-process-plugin-runtime.md)、[process-plugins.md](../../../docs/plugins/process-plugins.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@976d2a35`。以下为待实施方案。项目未上线，直接调整初始结构和全部调用方，无旧版本兼容、数据迁移或过渡接口。
- 读走对应的只读池，写使用单库唯一 writer。事务内复核版本、租约与准入。不得嵌套 writer，不持锁跨异步等待、网络或文件 IO，不依赖跨库原子提交。
- 插件不使用密钥。保留包及资产 SHA-256、管理员鉴权、按包授权、权限和宿主管理的 Site 凭据隔离。
- 媒体信息 worker 和远程读取并发默认各 1，范围 1–8。间隔默认 500 ms，范围 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 下文的代码片段说明关键判定或接口。末尾附录为完整测试补丁，使用独立副本与目标提交的 Cargo 产物通过 `rustc --test` 验证。命令在仓库根目录运行，普通测试最多同时执行两组，允许本机进程和回环监听，使用本地夹具。

## 复现准备

- [ ] 执行一次下列命令，提取并加入此方案的 2 个回归用例。若已加入则跳过。实现前只运行对应测试，先确认失败与描述一致。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-976d2a35-process.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 阻止空范围触发私有目录全量删除

**Files:** [lifecycle_and_upgrade.rs:105](../../../crates/api/src/http/plugins/lifecycle_and_upgrade.rs#L105)、[upgrade_ops.rs:68](../../../crates/api/src/plugins/upgrade_ops.rs#L68)、[upgrade_ops.rs:453](../../../crates/api/src/plugins/upgrade_ops.rs#L453)、[upgrade_switch.rs:111](../../../crates/api/src/plugins/upgrade_switch.rs#L111)、[upgrade_switch_exec.rs:192](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L192)、[upgrade.rs:101](../../../crates/store/src/plugins/upgrade.rs#L101)、[upgrade.rs:285](../../../crates/store/src/plugins/upgrade.rs#L285)。测试见 [process_plugin_supervisor.rs](../../../crates/api/tests/process_plugin_supervisor.rs)。

**Interfaces:** `PrepareUpgradeInput.reset_scopes: Option<Vec<PluginSecurityScope>>` 与 `PluginStatePolicy::Reset` 统一语义。建议在准备阶段以 400 拒绝显式空集合。省略字段表示全量，非空集合只处理列出的范围。

**实测**　保留一条 KV 和一个 `state.db`，请求 `state_policy="reset"`、`reset_scopes=[]`。准备成功，预览为零条 KV 和 blob。执行后 KV 仍为一条，`state.db` 消失，结果为 `private_data_removed=true`。Store 对空数组遍历零次，切包代码却把它解释成全量。

- [ ] 从附录加入 `review_976_empty_reset`，先执行下方命令。预期命中 1 项，在上述行为断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_976_empty_reset --test-threads=4
```

- [ ] 在 `prepare_upgrade` 解析权限范围后、预览和签发确认令牌前拒绝空列表。在服务层同样校验，避免内部调用跳过 HTTP 校验。响应说明需要省略该字段或明确指定至少一个范围。

```rust
if input.reset_scopes.as_ref().is_some_and(Vec::is_empty) {
    return Err(PluginServiceError::invalid(
        "plugin.invalid_reset_scopes", "reset_scopes must be omitted or nonempty",
    ));
}
```

- [ ] 在 `check_switch_preconditions` 读到确认信息后，先校验范围再消耗令牌、排空任务或创建切包操作。移除 `is_none_or(<[_]>::is_empty)`。建议从已校验的策略推导是否全量，去掉传递给执行层的独立布尔参数。

```rust
let is_full_reset = matches!(&state_policy_exec, PluginStatePolicy::Reset { scopes: None });
```

- [ ] 让 Store 的预览与清理共用非空校验。全量预览应明确说明是否删除进程私有目录。限定范围不得触发目录删除。对当前与目标插件类型使用一致判定，读取错误须中止准备或执行。
- [ ] 补齐省略、空数组、单 Site、多 Site、无权访问的 Site 以及 preserve 对照。空数组必须在准备阶段失败，检查包、KV、blob、目录和代次不变。保留原有全量与单 Site 测试。
- [ ] 复跑本节命令并确认 1 项通过，按下方验收命令跑对照。单独检查本任务的实现与测试差异。

### Task 2 · P1 · 切包后取消导致恢复跳过清理

**Files:** [upgrade_switch_exec.rs:130](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L130)、[upgrade_switch_exec.rs:218](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L218)、[staged_operations.rs:390](../../../crates/store/src/plugins/staged_operations.rs#L390)、[recovery.rs:62](../../../crates/api/src/plugins/recovery.rs#L62)、[recovery.rs:306](../../../crates/api/src/plugins/recovery.rs#L306)、[uninstall_purge.rs:213](../../../crates/api/src/plugins/uninstall_purge.rs#L213)、[app.sql:21](../../../crates/store/src/schema/v1/app.sql#L21)。测试见 [process_plugin_supervisor.rs](../../../crates/api/tests/process_plugin_supervisor.rs)。

**Interfaces:** 沿用 `cancel_plugin_operation_admin`、`finalize_recovered_switch_purge` 与 `purge_dir_sync`。增加内部持久化记录，键为 operation_id，保存 plugin_id、切换后 generation 和 package_hash。外部 `private_data_removed` 仅在清理完成时为真。

**实测**　用普通文件占据目录位置，使切包后的清理返回 409。移除障碍、放入 `private.db`，对同一操作按最新 revision 发送取消，得到 202。调用启动恢复后操作变为 `Succeeded / reconciled`，活动操作限制已解除，旧库文件仍存在。取消路径覆盖了清理阶段，恢复只核对了当前包和停用状态。

- [ ] 从附录加入 `review_976_cancel_purge`，先执行下方命令。预期命中 1 项，在上述行为断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_976_cancel_purge --test-threads=4
```

- [ ] 在 App 初始结构中增加专用记录，在切包事务内与代次变更、进入 `purging_private_data` 同时写入。关联操作必须存在，未完成清理前不可删除其记录。中间结果不得预写 `private_data_removed=true`，GET 和幂等重放只能展示未完成。

```sql
CREATE TABLE plugin_pending_switch_purges (
  operation_id TEXT PRIMARY KEY REFERENCES plugin_operations(operation_id),
  plugin_id TEXT NOT NULL, generation INTEGER NOT NULL, package_hash TEXT NOT NULL
);
```

- [ ] `cancel_plugin_operation_admin` 在事务内校验 revision 后先查待清理记录，若存在则返回 Conflict，保持原 claim、phase 和 active_operation_id。即使处于 resuming 也执行该检查。切包前仍遵循已有的取消语义。
- [ ] `recover_one_staged_operation` 和运行时对账均应优先查询待清理记录。即便阶段显示 cancel-requested，只要有待清理意图就进入同一恢复分支。仅哈希一致不能作为文件清理完成的证据。复核插件 ID、代次、当前操作所有权和进程目录独占条件，代次已变化时不得删除新目录。
- [ ] 在数据库锁外执行目录清理。已不存在视作完成，目录忙或 IO 错误保留待清理记录。成功后在 App 短事务中复核 claim 和代次，写最终结果、清除待清理记录、结算幂等响应并解除活动限制。前台、重放与恢复共用这条路径。
- [ ] 在附录断言外补充取消应返回 409、重放和 GET 不能提前返回清理成功。覆盖切包前取消、清理前进程退出、删完目录未提交即退出、重复恢复、代次变化和已有独占使用者。保留合法切包及回滚操作的正常取消对照。
- [ ] 复跑本节命令并确认 1 项通过，按下方验收命令跑对照。单独检查本任务的实现与测试差异。

## 验收

- [ ] 运行以下回归。新旧用例均须通过，确认过滤条件命中对应模块。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test api_suite_1 -- process_plugin_supervisor:: plugin_p1c_recovery:: plugin_slice_d_r9:: plugin_http_ops_tasks:: --test-threads=4
```

- [ ] 所有方案实施完成后执行以下检查。全量套件统一跑一次。通过后按任务分别提交实现和测试，开发文档保留本地，不提交、不推送。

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
@@ -1494,3 +1494,205 @@
         "scoped reset must not wipe global process plugin data dir"
     );
 }
+
+#[tokio::test]
+async fn review_976_cancel_purge() {
+    let env = TestEnv::new().await;
+    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
+    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
+    let installed = env.install_fixture(&pkg_v1).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
+    std::fs::write(&dir, b"obstacle").unwrap();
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
+    let (first, err) = send().await;
+    assert_eq!(first, StatusCode::CONFLICT, "{err}");
+    assert_eq!(err["error"]["code"], "plugin.private_purge_failed", "{err}");
+
+    let ops = env
+        .state
+        .store()
+        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
+        .unwrap();
+    let upg = ops.items.iter().find(|o| o.kind == "upgrade").unwrap();
+    assert_ne!(
+        upg.state,
+        store::plugins::PluginOperationState::Succeeded,
+        "upgrade reset must not settle as Succeeded before private dir purge"
+    );
+    let plugin = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
+    assert!(
+        plugin.active_operation_id.is_some(),
+        "plugin must stay fenced by active_operation_id until purge completes"
+    );
+
+    let (replay_status, replay_body) = send().await;
+    assert_ne!(
+        replay_body["data"]["state"], "succeeded",
+        "replay must not report succeeded before purge: {replay_status} {replay_body}"
+    );
+
+    std::fs::remove_file(&dir).unwrap();
+    std::fs::create_dir_all(&dir).unwrap();
+    std::fs::write(dir.join("private.db"), b"stale").unwrap();
+    let op_path = format!("/api/v1/plugin-operations/{}", upg.operation_id);
+    let (st, view) = env.get_json(&op_path).await;
+    assert_eq!(st, StatusCode::OK, "{view}");
+    let current_rev = view["data"]["revision"].as_i64().unwrap();
+    let (cancel_st, cancel) = env
+        .post_json(
+            &format!("{op_path}/cancel"),
+            &format!("\"{current_rev}\""),
+            "cancel-after-switch",
+            json!({"reason":"stop"}),
+        )
+        .await;
+    assert!(
+        matches!(cancel_st, StatusCode::ACCEPTED | StatusCode::CONFLICT),
+        "{cancel}"
+    );
+    api::plugins::recover_startup(&env.state).unwrap();
+    let after = env.state.store().get_plugin(PLUGIN_ID).unwrap().unwrap();
+    assert!(after.active_operation_id.is_none());
+    let ops_after = env
+        .state
+        .store()
+        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
+        .unwrap();
+    let upg_after = ops_after
+        .items
+        .iter()
+        .find(|o| o.kind == "upgrade")
+        .unwrap();
+    assert_eq!(
+        upg_after.state,
+        store::plugins::PluginOperationState::Succeeded
+    );
+    assert!(
+        !dir.exists(),
+        "cancel={cancel_st}, recovered={:?} phase={}, private.db exists={}",
+        upg_after.state,
+        upg_after.phase,
+        dir.join("private.db").exists()
+    );
+    let after_ver = env
+        .state
+        .store()
+        .get_plugin_version(PLUGIN_ID, &after.package_hash)
+        .unwrap()
+        .unwrap();
+    assert_eq!(after_ver.version, "0.2.0");
+}
+
+#[tokio::test]
+async fn review_976_empty_reset() {
+    let env = TestEnv::new().await;
+    let (pkg_v1, _, _) = build_process_fixture_package_version("0.1.0");
+    let (pkg_v2, _, _) = build_process_fixture_package_version("0.2.0");
+    let installed = env.install_fixture(&pkg_v1).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(&dir).unwrap();
+    let sentinel = dir.join("state.db");
+    std::fs::write(&sentinel, b"keep-for-scoped-reset").unwrap();
+
+    {
+        let db = rusqlite::Connection::open(env.state.store().data_dir().join("app.db")).unwrap();
+        db.execute(
+            "INSERT INTO plugin_kv (plugin_id, security_scope, key, revision, value) VALUES (?1, ?2, 'k1', 1, ?3)",
+            rusqlite::params![PLUGIN_ID, r#""Global""#, b"v1".as_slice()],
+        ).unwrap();
+    }
+    let uid = env.upload_package(&pkg_v2).await;
+    let (sp, bp) = env
+        .post_json(
+            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
+            &format!("\"{rev}\""),
+            "upg-scoped-prep",
+            json!({
+                "upload_id": uid,
+                "version": "0.2.0",
+                "state_policy": "reset",
+                "reset_scopes": [],
+                "target_config": { "use_schema_defaults": true },
+            }),
+        )
+        .await;
+    if matches!(
+        sp,
+        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
+    ) {
+        assert!(sentinel.exists());
+        return;
+    }
+    assert_eq!(sp, StatusCode::ACCEPTED, "{bp}");
+    let prep = &bp["data"]["result"];
+    let reauth = env.reauth("plugin:upgrade").await;
+    let (se, be) = env
+        .post_json(
+            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
+            &format!("\"{rev}\""),
+            "upg-scoped-exec",
+            json!({
+                "preparation_id": prep["preparation_id"],
+                "consent_token": prep["consent_token"],
+                "grants": [],
+                "state_policy": "reset",
+                "target_config_digest": prep["target_config_digest"],
+                "reauth_token": reauth,
+            }),
+        )
+        .await;
+    assert_eq!(se, StatusCode::ACCEPTED, "{be}");
+    assert_eq!(be["data"]["state"], "succeeded", "{be}");
+    let left = env
+        .state
+        .store()
+        .preview_plugin_state_reset(PLUGIN_ID, None)
+        .unwrap();
+    assert_eq!(
+        (left.kv_entries, sentinel.exists()),
+        (1, true),
+        "empty reset, preview={:?}, private_data_removed={:?}",
+        prep["state_diff"]["reset_preview"],
+        be["data"]["result"]["private_data_removed"]
+    );
+}
```

</details>
