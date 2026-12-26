# 进程插件卸载和同包重置的中断恢复 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 私有数据删除后仍能继续完成卸载。同一包的重置在切换前中断时，不得向管理员报告成功。

**Architecture:** 沿用 App 库操作记录和 PendingPrivatePurge，记录操作所有权与不可逆清理进度。前台、取消对账、启动恢复共享同一套提交证据。

**Tech Stack:** Rust 2024、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/adr/0014-process-plugin-runtime.md`](../../../docs/adr/0014-process-plugin-runtime.md)、[`docs/plugins/process-plugins.md`](../../../docs/plugins/process-plugins.md)。

## Global Constraints

- 审查范围 `origin/main@92eab65f...feat/marker-detection@fcd6eb8d`。以下均为待实施步骤。项目未上线，直接更新初始定义和调用方，不做数据迁移或兼容层。
- 通过对应读池读取，每库仅一个 writer，写事务内复核版本、所有权和准入。禁止嵌套 writer 或持锁跨异步等待、网络与文件 IO。跨库按可重放步骤处理。
- 插件不使用密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查和宿主管理的 Site 凭据隔离。
- 媒体信息 worker 和远程读取并发默认各 1，可调 1–8，读取间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 在支持本机子进程和回环监听的环境执行，普通测试最多同时两组。全部测试采用本地临时夹具。独立副本使用当前提交的 Cargo 产物和 `rustc --test` 编译对应测试模块。下文用仓库正式测试入口执行。

## Review Focus

1. 清理后最终删除插件的事务失败，去除故障后可继续完成。
2. 清理前取消可安全止步，开始清理后不能丢弃恢复所需记录。
3. 插件代次变化、进程未停或目录仍被占用时保护新数据。
4. 同包重置停在认领之后、提交之前，不能仅凭包摘要相等宣告成功。
5. 已提交并等待清理的重置、保留数据的切换和反复重启均能正确对账。

---

## 复现准备

- [ ] 在仓库根目录执行一次以下命令，加入附录中 2 项已复现的诊断。若已应用，跳过此步。每个任务先运行对应测试，确认失败在描述的行为断言。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-fcd6eb8d-process.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 卸载已删除私有数据，后续数据库错误却让卸载永久失败

**Files:** [`crates/api/src/plugins/uninstall_purge.rs:40`](../../../crates/api/src/plugins/uninstall_purge.rs#L40)、[`crates/api/src/plugins/uninstall_purge.rs:170`](../../../crates/api/src/plugins/uninstall_purge.rs#L170)、[`crates/api/src/plugins/uninstall_purge.rs:195`](../../../crates/api/src/plugins/uninstall_purge.rs#L195)、[`crates/api/src/plugins/uninstall_purge.rs:351`](../../../crates/api/src/plugins/uninstall_purge.rs#L351)、[`crates/api/src/plugins/lifecycle_ops.rs:614`](../../../crates/api/src/plugins/lifecycle_ops.rs#L614)、[`crates/api/src/plugins/op_settlement.rs:225`](../../../crates/api/src/plugins/op_settlement.rs#L225)、[`crates/api/src/plugins/recovery.rs:62`](../../../crates/api/src/plugins/recovery.rs#L62)、[`crates/store/src/plugins/staged_operations.rs:394`](../../../crates/store/src/plugins/staged_operations.rs#L394)、[`crates/store/src/plugins/staged_operations.rs:470`](../../../crates/store/src/plugins/staged_operations.rs#L470)、[`crates/store/src/plugins/staged_operations.rs:500`](../../../crates/store/src/plugins/staged_operations.rs#L500)、[`crates/store/src/plugins/staged_operations.rs:569`](../../../crates/store/src/plugins/staged_operations.rs#L569)、[`crates/store/src/schema/v1/app.sql:27`](../../../crates/store/src/schema/v1/app.sql#L27)。测试见 [`crates/api/tests/process_plugin_supervisor.rs`](../../../crates/api/tests/process_plugin_supervisor.rs)。

**Interfaces:** 扩展初始表 plugin_pending_private_purges 的 op_kind 约束，允许 `uninstall`。沿用 PendingPrivatePurge 字段。为卸载增加 Store 条件结算方法，入参包括 claim、插件 ID、代次、包摘要及完成时间，返回已结算的操作。切包和重置原有的插件必须存在检查仍保留。

**实测**　在已明确选择删除私有数据的卸载中，用触发器拒绝最终 DELETE ON plugins。HTTP 返回 500，原私有文件已经消失。解除故障后运行 recover_startup，插件仍存在，操作为 Failed/uninstall-failed。当前流程只记录阶段和结果，未建立能阻止通用失败结算的待清理记录。

- [ ] 检查附录 `review_fcd_uninstall_after_purge` 的前置条件，运行以下命令。预期命中 1 项并重现上述结果。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_fcd_uninstall_after_purge --test-threads=4
```

- [ ] 先在 App 短事务里复核删除授权、认领、取消标志、插件归属、停用状态、generation 和 package_hash。与 uninstall-purge-pending 阶段一起登记 operation_id 绑定的待办。若取消先提交则不开始清理。登记失败时保证私有文件未动。无删除授权的卸载保持现有路径。
- [ ] 让通用失败结算、取消与启动对账先检查该待办。已进入清理阶段的可恢复错误保留活动操作和失败上下文，按现有队列节奏重试，不能转为终态或允许同插件重装覆盖。即使清理已执行而落库失败，也要能重放。取消竞争属于新增对照场景。
- [ ] 复用停止进程和目录独占准入，重新确认归属后在数据库事务外执行 purge_dir_sync。目录缺失在相同待办下可视为已清理，权限错误必须保留。成功后按操作和代次条件写 dir_purged。已置位时重启跳过删除，任何代次或摘要冲突均停止破坏性操作并记录原因。
- [ ] 在单个 App 事务内重新验证 claim 和待办，条件删除插件、写最终结果、结算命令和操作、清除待办。抽出复用现有事务的底层写入，避免嵌套事务。卸载成功后插件行已不存在，不要直接套用要求插件仍在的切包结算。提交后再刷新注册表并使缓存失效，失败可单独补做。
- [ ] 补测重点 1–3。分别在登记前、清理后标记前、标记后最终提交前中断。断言两次恢复后插件不存在、操作只成功一次、待办已清、其他插件和新代次文件不受影响。补测取消、进程未退出、目录占用、保留数据卸载及真实删除错误。
- [ ] 复跑本节命令确认 1 项通过。核对下方相关对照，审查差异后按任务暂存实现及测试，避免包含其他未通过的用例。

### Task 2 · P2 · 同包重置未提交，恢复却返回 switched

**Files:** [`crates/api/src/plugins/recovery.rs:307`](../../../crates/api/src/plugins/recovery.rs#L307)、[`crates/api/src/plugins/recovery.rs:656`](../../../crates/api/src/plugins/recovery.rs#L656)、[`crates/api/src/plugins/uninstall_purge.rs:326`](../../../crates/api/src/plugins/uninstall_purge.rs#L326)、[`crates/api/src/plugins/upgrade_ops.rs:435`](../../../crates/api/src/plugins/upgrade_ops.rs#L435)、[`crates/api/src/plugins/upgrade_switch.rs:588`](../../../crates/api/src/plugins/upgrade_switch.rs#L588)、[`crates/api/src/plugins/upgrade_switch_exec.rs:255`](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L255)。测试见 [`crates/api/tests/process_plugin_supervisor.rs`](../../../crates/api/tests/process_plugin_supervisor.rs)。

**Interfaces:** 对账按 operation_id 读取切换事务的结果。只有已提交的终态或本次操作写入、代次和包摘要都匹配的清理待办能证明切换已执行。保留现有 prepare、操作查询和恢复入口。

**实测**　通过实际 prepare 接受同包同版本请求，再用 Store 的 begin_staged_plugin_operation 和 claim_staged_plugin_operation 模拟认领后、切换前中断。启动恢复报告 Succeeded/switched，但 generation 仍为 0，私有文件原样存在。当前停用状态和摘要在操作前就已满足。

- [ ] 检查附录 `review_fcd_same_hash_reset` 的前置条件，运行以下命令。预期命中 1 项并重现上述结果。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_fcd_same_hash_reset --test-threads=4
```

- [ ] 追踪重置事务中写入 generation、目标包、活动操作和清理待办的位置，确保这些变更在同一 App 事务中提交。已完成的操作按原结果返回，待清理操作必须同时核对 op_kind、operation_id、plugin_id、generation、package_hash 及活动操作归属，核验通过才进入已有恢复清理分支。
- [ ] 对尚无提交证据的 reset 请求，撤掉正常恢复和取消对账中仅按摘要相等且停用就成功的分支。沿用 recovery-aborted 结算尚未提交的重置，已请求取消时按取消语义结束。保留文件和旧代次，释放认领，不删除目录。preserve 仍通过 try_roll_forward_preserve_upgrade 的前置校验再推进。
- [ ] 覆盖重点 4、5。补齐同包不同操作、切换前取消、提交后清理中断、清理后结算失败、不同包以及保留数据模式。分别核对最终状态、代次变化、文件、活动操作和待办。重复恢复不能二次递增代次或再次清理已重建的目录。
- [ ] 复跑本节命令确认 1 项通过。核对下方相关对照，审查差异后按任务暂存实现及测试，避免包含其他未通过的用例。

## 验收

- [ ] 本方案全部任务完成后运行以下对照。新旧用例都应通过，核对过滤条件命中实际测试。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- process_plugin_supervisor:: process_plugin_proxy:: --test-threads=4
```

- [ ] 全部方案实施后统一执行下列检查，完整 workspace 套件只跑一次。验证通过后在当前分支按任务提交实现与测试，方案仅本地保留，不提交、不推送。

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
@@ -2248,3 +2248,114 @@
         "preserve upgrade must keep private dir"
     );
 }
+
+#[tokio::test]
+async fn review_fcd_uninstall_after_purge() {
+    let env = TestEnv::new().await;
+    let (pkg, _, _) = build_process_fixture_package();
+    let installed = env.install_fixture(&pkg).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
+    std::fs::create_dir_all(&dir).unwrap();
+    let sentinel = dir.join("private.db");
+    std::fs::write(&sentinel, b"old").unwrap();
+    let store = env.state.store();
+    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
+    db.execute_batch("CREATE TRIGGER fail_uninstall BEFORE DELETE ON plugins BEGIN SELECT RAISE(ABORT,'temporary failure'); END;").unwrap();
+
+    let url = format!("/api/v1/plugins/{PLUGIN_ID}/uninstall");
+    let (first, err) = env
+        .send(
+            Request::post(&url)
+                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+                .header("if-match", format!("\"{rev}\""))
+                .header("idempotency-key", "uninstall-recover-1")
+                .header("content-type", "application/json")
+                .body(Body::from(json!({"remove_private_data": true}).to_string()))
+                .unwrap(),
+        )
+        .await;
+    assert!(!first.is_success(), "{err}");
+    assert!(!sentinel.exists());
+    assert!(store.get_plugin(PLUGIN_ID).unwrap().is_some());
+    db.execute_batch("DROP TRIGGER fail_uninstall").unwrap();
+    api::plugins::recover_startup(&env.state).unwrap();
+    let ops = store
+        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
+        .unwrap();
+    let op = ops.items.iter().find(|op| op.kind == "uninstall").unwrap();
+    assert_eq!(
+        (store.get_plugin(PLUGIN_ID).unwrap().is_none(), op.state),
+        (true, store::plugins::PluginOperationState::Succeeded),
+        "initial={first}, phase={}",
+        op.phase
+    );
+}
+#[tokio::test]
+async fn review_fcd_same_hash_reset() {
+    use store::plugins::{
+        AcceptStagedPluginOperation, CanonicalPluginRequest, PluginCommandCause,
+        PluginOperationState, PluginSubject, StagedPluginIntent, StagedPluginOpKind,
+    };
+    let env = TestEnv::new().await;
+    let (pkg, _, _) = build_process_fixture_package_version("0.1.0");
+    env.install_fixture(&pkg).await;
+    let store = env.state.store();
+    let cur = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
+    let dir = plugin_data_dir(store.data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(&dir).unwrap();
+    let sentinel = dir.join("private.db");
+    std::fs::write(&sentinel, b"old").unwrap();
+    let uid = env.upload_package(&pkg).await;
+    let (status,body)=env.post_json(&format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
+    &format!("\"{}\"",cur.revision),"same-prepare",json!({
+        "upload_id":uid,"version":"0.1.0","state_policy":"reset","target_config":{"use_schema_defaults":true}
+    })).await;
+    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
+    let result = &body["data"]["result"];
+    assert_eq!(result["package_hash"], cur.package_hash);
+    let acc = store
+        .begin_staged_plugin_operation(&AcceptStagedPluginOperation {
+            subject: PluginSubject::User(domain::UserId::default()),
+            idempotency_key: "same-claim".into(),
+            request: CanonicalPluginRequest {
+                method: "POST".into(),
+                path: format!("/plugins/{PLUGIN_ID}/upgrade"),
+                body_digest: [8; 32],
+            },
+            op_kind: StagedPluginOpKind::Upgrade,
+            expected_revision: cur.revision,
+            intent: StagedPluginIntent {
+                target_plugin_id: PLUGIN_ID.into(),
+                package_hash: Some(cur.package_hash.clone()),
+                version: Some("0.1.0".into()),
+                artifact_path: Some(format!("plugins/uploads/{uid}/package.cmplugin")),
+                state_policy: Some("reset".into()),
+                target_config_digest: Some(result["target_config_digest"].as_str().unwrap().into()),
+                grants: vec![],
+            },
+            cause: PluginCommandCause::root("same-claim".to_owned()),
+        })
+        .unwrap();
+    let id = acc.operation.operation_id;
+    store
+        .claim_staged_plugin_operation(id, acc.operation.revision, 0, 1_700_000_000)
+        .unwrap();
+    api::plugins::recover_startup(&env.state).unwrap();
+    let after = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
+    let op = store
+        .get_plugin_operation_admin(id)
+        .unwrap()
+        .unwrap()
+        .operation;
+    assert!(
+        !(op.state == PluginOperationState::Succeeded
+            && sentinel.exists()
+            && after.generation == cur.generation),
+        "state={:?}, phase={}, generation={}, unchanged private file",
+        op.state,
+        op.phase,
+        after.generation
+    );
+}
```

</details>
