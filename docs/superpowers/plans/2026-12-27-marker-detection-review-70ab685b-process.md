# 同包保留数据时的授权变更和取消对账 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 同一包以 `preserve` 切换时，只有当前操作实际提交授权、配置与代次后才能报告成功。尚未切换的操作被取消后，应明确显示已取消。

**Architecture:** App 库的一次切换事务同时更新插件和操作终态。恢复依据当前 operation_id 的持久记录决定是否重放，取消对账只核实已发生的效果。复用现有的包、配置摘要和目标授权验证。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、进程插件测试夹具。

**Spec:** [`docs/adr/0013-wasm-plugin-runtime.md`](../../../docs/adr/0013-wasm-plugin-runtime.md)、[`docs/adr/0014-process-plugin-runtime.md:66`](../../../docs/adr/0014-process-plugin-runtime.md#L66)、[`docs/plugins/process-plugins.md:253`](../../../docs/plugins/process-plugins.md#L253)。授权替换行为见 [`crates/store/src/plugins/upgrade.rs:214`](../../../crates/store/src/plugins/upgrade.rs#L214)。

## Global Constraints

- 基准 `origin/main@92eab65f`，审查提交 `feat/marker-detection@70ab685b`。当前文档只记录复现与计划。项目未上线，无需升级、迁移和兼容逻辑。
- Rust 2024。每个数据库使用独立读池和唯一 writer，事务内复核所有权和版本。禁止嵌套 writer、持锁跨 await 或文件及网络 IO。每个生产文件最多 800 行，每个生产函数最多 120 行，单个测试文件最多 3000 行。
- 插件不使用密钥。保留包与资产 SHA-256 校验、管理员鉴权、按包授权、权限检查与宿主管理的 Site 凭据隔离。
- 在允许本机回环和子进程的环境运行。以下任务共用测试补丁，先在仓库根目录应用一次。诊断在隔离副本使用当前提交的 Cargo 依赖产物和 `rustc --test` 各执行两轮。实施时通过已注册的 `api_suite_4` 运行。

## Review Focus

1. 同包同版本撤掉全局 `library:read`，正常操作与中断恢复都必须按目标授权集结算。
2. 同一个包请求新授权或更窄的授权范围，旧授权不能冒充新授权。
3. 用户在切换提交前请求取消，恢复应保留旧配置和授权，明确告知未生效。
4. 配置摘要已变化、包不可用或目标授权不再有效，恢复不得绕过重新校验。
5. 切换已提交、清理私有数据尚未完成或多次启动，不能再次切换、重复递增代次或误删私有文件。

---

## 复现准备

- [ ] 核对测试文件 [`crates/api/tests/process_plugin_supervisor.rs`](../../../crates/api/tests/process_plugin_supervisor.rs)，只在尚未加入附录用例时执行。先检查补丁，再应用到工作区。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-70ab685b-process.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

## 文件与责任

- [`crates/api/src/plugins/recovery.rs:307`](../../../crates/api/src/plugins/recovery.rs#L307) 和 [`crates/api/src/plugins/recovery.rs:656`](../../../crates/api/src/plugins/recovery.rs#L656) 分别处理取消和普通恢复。当前文件已有 793 行，优先移除两处仅凭摘要和停用状态判断成功的分支。
- [`crates/api/src/plugins/upgrade_switch.rs:593`](../../../crates/api/src/plugins/upgrade_switch.rs#L593) 保存目标意图，[`crates/api/src/plugins/upgrade_switch_exec.rs:261`](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L261) 在前台执行切换，[`crates/api/src/plugins/recovery_rollforward.rs:160`](../../../crates/api/src/plugins/recovery_rollforward.rs#L160) 负责恢复时验证与提交。
- [`crates/store/src/plugins/grants.rs:64`](../../../crates/store/src/plugins/grants.rs#L64) 读取当前包仍有效的授权。[`crates/store/src/plugins/reconciliation.rs:228`](../../../crates/store/src/plugins/reconciliation.rs#L228) 映射操作效果和终态。测试放入现有 [`crates/api/tests/process_plugin_supervisor.rs`](../../../crates/api/tests/process_plugin_supervisor.rs)。

### Task 1 · P1 · 修复同包切换未提交却报告授权撤销成功

**Interfaces:** 保留 `recover_staged_upgrade_or_rollback` 和 `try_roll_forward_preserve_upgrade`。后者返回 `Result<bool, PluginServiceError>`，只有当前切换事务已提交才返回 `Ok(true)`。`Ok(false)` 表示无法按意图继续切换。保留原有暂时性错误的重试语义。

**实测**　先经实际安装和 HTTP 切换授予全局 `library:read`，再对同包发起 `preserve`，目标授权为空。正常 HTTP 操作能撤销授权并把代次从 1 推进到 2。对照组通过相同的 HTTP prepare 后使用 Store 公开的登记和认领入口构造切换前中断。调用 `recover_startup` 后得到 `Succeeded/switched`，代次仍为 1，有效授权里仍有 `library:read`。本次验证了保存的权限状态，未实际调用插件读取媒体。

- [ ] 运行正常对照和中断用例。修复前应命中两项，正常对照通过，中断用例因旧授权仍在而失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_70_preserve_normal review_70_preserve_revocation --test-threads=4
```

- [ ] 检查 [`crates/api/src/plugins/upgrade_switch_exec.rs:307`](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L307) 的提交边界和 [`crates/api/src/plugins/uninstall_purge.rs:313`](../../../crates/api/src/plugins/uninstall_purge.rs#L313) 的无待办成功路径。前台普通切换在同一事务写操作终态。旧包从一开始就可能与目标摘要相同。仍处于非终态且没有当前操作的清理记录时，不可从摘要推断提交已完成。
- [ ] 删除普通恢复中的同摘要成功捷径。保留终态跳过和当前操作待清理分支。其余 `preserve` 先按如下条件调用已有恢复逻辑。验证不通过则进入已有 `recovery-aborted` 分支。读写忙保持可重试。

```rust
if intent.state_policy.as_deref() == Some("preserve")
    && let Some(target_hash) = intent.package_hash.as_deref()
    && try_roll_forward_preserve_upgrade(
        state, claim, &plugin, intent, target_hash,
        actor.unwrap_or_default(), now, foreground, resume_ctx,
    )?
{
    return Ok(());
}
```

- [ ] 对照 [`crates/api/src/plugins/recovery_rollforward.rs:189`](../../../crates/api/src/plugins/recovery_rollforward.rs#L189) 和 [`crates/store/src/plugins/upgrade.rs:159`](../../../crates/store/src/plugins/upgrade.rs#L159)。复用现有版本时也重新校验目标配置摘要、授权对象、活动操作及插件版本。在一个 App 事务内传入 `target_grants: intent.grants.clone()`，执行切换、任务绑定和操作结算。提交失败应回滚全部写入，防止只写成功结果。提交后再刷新注册表和缓存。
- [ ] 强化附录断言。对于准备仍有效的夹具，明确要求操作成功、授权为空、代次仅加 1、私有文件不变。第二次恢复后结果一致。增加重点 2、4、5 的变体，分别检查不同授权范围、配置失效、写入故障和已提交操作。对不可恢复的请求明确失败并保留旧授权。
- [ ] 重跑本节两项测试，均应通过。核对已有 `review_fcd_same_hash_reset`、清理中断和正常不同包切换均不受影响，单独暂存本任务实现和测试。

### Task 2 · P2 · 取消切换时避免虚报已生效

**Interfaces:** [`crates/api/src/plugins/recovery.rs:267`](../../../crates/api/src/plugins/recovery.rs#L267) 的 `evaluate_cancel_requested_staged_op` 生成 `CancelStagedResolution`，再由 [`crates/api/src/plugins/recovery.rs:408`](../../../crates/api/src/plugins/recovery.rs#L408) 调用 `reconcile_plugin_command`。无切换效果时用 `PluginReconciliationOutcome::ConfirmedNoEffect`，现有 Store 会映射为 `Cancelled`。

**实测**　同样的中断位置，调用 `cancel_plugin_operation_admin` 后确认阶段为 `cancel-requested`。启动恢复将其写成 `Succeeded/reconciled`。代次保持 1，原授权仍在。用户请求取消后保留旧授权符合预期，错误在于回执宣称操作成功。

- [ ] 运行取消用例。修复前应命中一项并失败。仅修普通恢复不会修复这条独立路径。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_70_preserve_cancel --test-threads=4
```

- [ ] 删除取消评估中同摘要且停用就返回成功的判断。保留当前 operation_id 对应的 drain 和待清理处理。取消分支不得调用普通恢复去执行新切换。对未提交切换保留初始 `ConfirmedNoEffect`，不重建任务绑定或更新代次。
- [ ] 维持 Store 的 revision、generation、attempt 与已确认效果检查。取消与成功提交竞争时重新读取终态，以已提交的操作为准。临时错误保留待对账状态，不能用取消覆盖已发生的效果。
- [ ] 将取消用例的最终断言收紧为 `Cancelled`、代次不变、原授权及私有文件保留。验证重复恢复与幂等查询一致。补测重点 3、5 中取消早于认领、晚于提交、已有私有数据清理待办的边界。
- [ ] 重跑取消用例并确认通过。独立审查取消和普通恢复的决策，确认未改变其他操作类型，暂存本任务实现和测试。

## 验收

- [ ] 以下三个新用例和原有生命周期、代理回归全部通过。核对实际授权列表、代次、操作查询结果和文件，单看 HTTP 状态码不足以判断成功。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- process_plugin_supervisor:: process_plugin_proxy:: --test-threads=4
```

- [ ] 两份方案全部实施后统一执行下列检查。全量套件使用独占槽位，只运行一次。全部通过后在当前分支按任务提交实现与测试，文档本地保留，不推送。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

## 附录 · 已运行的复现测试

<details>
<summary>展开测试补丁</summary>

```diff
diff --git a/crates/api/tests/process_plugin_supervisor.rs b/crates/api/tests/process_plugin_supervisor.rs
--- a/crates/api/tests/process_plugin_supervisor.rs
+++ b/crates/api/tests/process_plugin_supervisor.rs
@@ -2646,3 +2646,125 @@
         gen_after
     );
 }
+
+#[tokio::test]
+async fn review_70_preserve_revocation() {
+    check_same_package_preserve("recover").await;
+}
+
+#[tokio::test]
+async fn review_70_preserve_cancel() {
+    check_same_package_preserve("cancel").await;
+}
+
+#[tokio::test]
+async fn review_70_preserve_normal() {
+    check_same_package_preserve("normal").await;
+}
+
+async fn check_same_package_preserve(path: &str) {
+    use store::plugins::{
+        AcceptStagedPluginOperation, CanonicalPluginRequest, PluginCommandCause,
+        PluginOperationState, PluginSubject, StagedPluginIntent, StagedPluginOpKind,
+    };
+    let env = TestEnv::new().await;
+    let (pkg, _, _) = build_process_fixture_package_version("0.1.0");
+    env.install_fixture(&pkg).await;
+    let store = env.state.store();
+    let initial = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
+    let upload = env.upload_package(&pkg).await;
+    let (st, prepared) = env.post_json(
+        &format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
+        &format!("\"{}\"", initial.revision), "baseline-prepare",
+        json!({"upload_id":upload, "version":"0.1.0", "state_policy":"preserve",
+            "target_config":{"use_schema_defaults":true}}),
+    ).await;
+    assert_eq!(st, StatusCode::ACCEPTED, "{prepared}");
+    let prep = &prepared["data"]["result"];
+    let auth = env.reauth("plugin:upgrade").await;
+    let (st, response) = env.post_json(
+        &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
+        &format!("\"{}\"", initial.revision), "baseline-grant",
+        json!({"preparation_id":prep["preparation_id"], "consent_token":prep["consent_token"],
+            "state_policy":"preserve", "reauth_token":auth,
+            "grants":[{"capability":"library:read", "scope":"Global", "sensitive":false}],
+            "target_config_digest":prep["target_config_digest"]}),
+    ).await;
+    assert_eq!(st, StatusCode::ACCEPTED, "{response}");
+    assert_eq!(response["data"]["state"], "succeeded", "{response}");
+    assert_eq!(store.get_plugin_grants(PLUGIN_ID).unwrap().len(), 1);
+    let cur = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
+    let dir = plugin_data_dir(store.data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(&dir).unwrap();
+    let sentinel = dir.join("private.db");
+    std::fs::write(&sentinel, b"old").unwrap();
+    let uid = env.upload_package(&pkg).await;
+    let (status,body)=env.post_json(&format!("/api/v1/plugins/{PLUGIN_ID}/upgrades/prepare"),
+    &format!("\"{}\"",cur.revision),"same-prepare",json!({
+        "upload_id":uid,"version":"0.1.0","state_policy":"preserve","target_config":{"use_schema_defaults":true}
+    })).await;
+    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
+    let result = &body["data"]["result"];
+    assert_eq!(result["package_hash"], cur.package_hash);
+    if path == "normal" {
+        let auth = env.reauth("plugin:upgrade").await;
+        let (st, response) = env.post_json(
+            &format!("/api/v1/plugins/{PLUGIN_ID}/upgrade"),
+            &format!("\"{}\"", cur.revision), "ordinary-revoke",
+            json!({"preparation_id":result["preparation_id"], "consent_token":result["consent_token"],
+                "state_policy":"preserve", "reauth_token":auth, "grants":[],
+                "target_config_digest":result["target_config_digest"]}),
+        ).await;
+        assert_eq!(st, StatusCode::ACCEPTED, "{response}");
+        assert_eq!(response["data"]["state"], "succeeded", "{response}");
+        assert!(store.get_plugin_grants(PLUGIN_ID).unwrap().is_empty());
+        assert_eq!(store.get_plugin(PLUGIN_ID).unwrap().unwrap().generation, cur.generation + 1);
+        return;
+    }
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
+                state_policy: Some("preserve".into()),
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
+    if path == "cancel" {
+        let rev = store.get_plugin_operation_admin(id).unwrap().unwrap().operation.revision;
+        store.cancel_plugin_operation_admin(id, rev, 1_700_000_001).unwrap();
+        let pending = store.get_plugin_operation_admin(id).unwrap().unwrap().operation;
+        assert_eq!(pending.phase, "cancel-requested");
+    }
+    api::plugins::recover_startup(&env.state).unwrap();
+    let after = store.get_plugin(PLUGIN_ID).unwrap().unwrap();
+    let op = store
+        .get_plugin_operation_admin(id)
+        .unwrap()
+        .unwrap()
+        .operation;
+    let remaining = store.get_plugin_grants(PLUGIN_ID).unwrap();
+    assert!(sentinel.is_file());
+    assert!(op.state != PluginOperationState::Succeeded ||
+        (remaining.is_empty() && after.generation > cur.generation),
+        "state={:?}, phase={}, generation={} -> {}, grants={remaining:?}",
+        op.state, op.phase, cur.generation, after.generation);
+}
```

</details>
