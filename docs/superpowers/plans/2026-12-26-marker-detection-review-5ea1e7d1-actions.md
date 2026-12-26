# 进程插件动作确认与刷新重试 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 SDK 接受的动作 ID 可以被宿主正确确认，避免临时写库失败造成刷新任务永久丢失。

**Architecture:** 将动作 ID 作为单个 URL 路径段编码。扫描队列显式区分业务拒绝与可重试的运行故障，两种刷新入口共享处理规则。

**Tech Stack:** Rust 2024、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/adr/0014-process-plugin-runtime.md`](../../../docs/adr/0014-process-plugin-runtime.md)、[`docs/plugins/process-plugins.md:389`](../../../docs/plugins/process-plugins.md#L389)、[`docs/plugins/process-plugins.md:437`](../../../docs/plugins/process-plugins.md#L437)。

## Global Constraints

- 基线 `origin/main@92eab65f`，目标 `feat/marker-detection@5ea1e7d1`。以下为待实施方案。项目尚未上线，直接修改初始定义和所有调用点，不做升级迁移或兼容层。
- 读走对应读池。每库唯一 writer，写事务内复核准入和版本，禁止嵌套 writer、跨库原子性假设及持锁跨异步等待、网络或文件 IO。
- 插件不使用密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查和 Site 凭据隔离。
- 媒体信息 worker 和远程读并发默认各 1，可调 1–8。间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 使用本机夹具。普通测试最多同时执行两组，须支持本机进程和回环监听。下列测试仅在独立副本中运行，未更改仓库测试文件。

## Review Focus

1. 含空格或中文的动作 ID 需要原样往返。
2. 含百分号的原始 ID 不得与解码后的另一个 ID 混淆。
3. 宿主已写回执但发送 Ack 失败，重投不能重复扫描。
4. Library 事务失败时动作应保留待处理，故障解除后可继续。
5. 明确的无权操作和参数冲突仍应拒绝，不能造成永久重试。

---

## 复现准备

- [ ] 在仓库根目录提取附录测试并加入 [`crates/api/tests/process_plugin_proxy.rs`](../../../crates/api/tests/process_plugin_proxy.rs)。只执行一次。审查时以当前提交的 Cargo 产物编译独立 `rustc --test` 入口，两轮都在下文的行为断言失败。实施时使用已登记的 Cargo 入口。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-5ea1e7d1-actions.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P2 · 动作 ID 直接拼入路径，导致 Ack 无法送达

**Files:** [`crates/api/src/plugins/process/action_consumer.rs:767`](../../../crates/api/src/plugins/process/action_consumer.rs#L767)、[`crates/api/src/plugins/process/action_consumer.rs:777`](../../../crates/api/src/plugins/process/action_consumer.rs#L777)、[`crates/api/src/plugins/process/uds_client.rs:85`](../../../crates/api/src/plugins/process/uds_client.rs#L85)、[`sdk/crawler-process-plugin-sdk/src/actions.rs:150`](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L150)、[`sdk/crawler-process-plugin-sdk/src/actions.rs:177`](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L177)。测试见 [`crates/api/tests/process_plugin_proxy.rs`](../../../crates/api/tests/process_plugin_proxy.rs)。

**Interfaces:** 保留 `send_ack` 的调用方式。新增 `crates/api/src/plugins/process/action_consumer/ack.rs`，迁入确认逻辑并实现 `ack_path(action_id: &str) -> Result<String, String>`。原文件已达 793 行。

**实测**　SDK 接受 `batch 2`，宿主已记录 Applied。再次对账仍然读到 1 条待处理动作，预期为 0。宿主把空格原样拼入 `/actions/{action_id}/ack`，UDS 请求构造失败，同一条回执会反复补发。

- [ ] 确认附录中的 `review_5ea_ack_id` 已加入上述测试模块。执行下列命令，预期命中 1 个测试，并在上文所述断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_5ea_ack_id --test-threads=4
```

- [ ] 用现有 URL 库的路径段 API 编码原始 ID，只构造单个路径段，向 UDS 传相对路径。不要对整条路径编码，也不要使用会把空格变成加号的表单编码。数据库、SSE 和待处理队列继续以原始 ID 为键。
- [ ] 在 SDK 和协议中统一空 ID、控制字符、纯点路径段等不可表示输入的处理，在入队前明确拒绝并返回错误。保留可表示的非 ASCII ID。成功回执、拒绝回执和补发使用同一个编码实现，确认失败应保留已提交回执。
- [ ] 覆盖重点 1、2、3。通过 SDK 的 debug enqueue 和宿主 drain 入口测试空格、中文、百分号、斜杠与已含百分号编码的普通字符串。分别断言只确认目标 ID，第二轮待处理为零。模拟 Ack 丢失后再次对账，检查扫描条数与 dirty_rev 不增加。
- [ ] 复跑本节测试，确认命中 1 项并通过。再跑下方对照，单独核查本任务的实现和测试差异。按任务暂存，避免把下一任务仍失败的测试带入提交。

### Task 2 · P2 · Library 扫描接收失败被永久记成拒绝

**Files:** [`crates/api/src/plugins/process/action_consumer/refresh_targets.rs:212`](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L212)、[`crates/api/src/plugins/process/action_consumer/refresh_targets.rs:451`](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L451)、[`crates/api/src/plugins/process/action_consumer.rs:302`](../../../crates/api/src/plugins/process/action_consumer.rs#L302)、[`crates/api/src/scan_operations.rs:257`](../../../crates/api/src/scan_operations.rs#L257)、[`crates/api/src/scan_operations/plugin_refresh.rs:57`](../../../crates/api/src/scan_operations/plugin_refresh.rs#L57)、[`crates/store/src/scan_operations/connection.rs:56`](../../../crates/store/src/scan_operations/connection.rs#L56)。测试见 [`crates/api/tests/process_plugin_proxy.rs`](../../../crates/api/tests/process_plugin_proxy.rs)。

**Interfaces:** `enqueue_multi_library_refresh` 与 `enqueue_explicit_refresh` 复用同一错误分类。动作处理沿用 `Option<ActionDecision>`，可恢复故障返回 None，终态拒绝返回 Some。保留持久化的请求摘要和冲突检查。

**实测**　用临时 SQLite 触发器让 `plugin_refresh_actions` 插入失败。Library 事务完整回滚，扫描为 0，但 App 仍保存 Rejected 并 Ack。移除故障后再次对账，结果仍为 Rejected、扫描为 0。实际测试注入的是 SQL 语句失败，未模拟物理磁盘损坏。

- [ ] 确认附录中的 `review_5ea_refresh_write_retry` 已加入上述测试模块。执行下列命令，预期命中 1 个测试，并在上文所述断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_5ea_refresh_write_retry --test-threads=4
```

- [ ] 在扫描入口保留存储故障的可重试语义。建议给 `ScanEnqueueError` 增加 `StorageUnavailable`，在 Store 错误仍有类型时分类，不解析错误字符串。对于本次注入的接收事务错误和未知内部写失败，记录上下文并保留待办，不向插件发送终态拒绝。
- [ ] 为两个刷新入口统一处理 Busy、临时重配置和接收事务失败。保留原始动作 ID，下一次按现有游标周期重投。避免写 App 终态或发送 Ack。对不可恢复的参数错误、权限不足、确定的摘要冲突仍持久化拒绝并确认。错误明细写入宿主日志，插件只接收稳定原因。
- [ ] 覆盖重点 3、4、5。分别测试 paths、明确 Library、同一动作涉及两个 Library 时第二库失败。故障期间不应有部分接收、成功回执或 dirty_rev 变化。恢复后每个目标恰好接收一次。继续运行 App 回执丢失、目录删除后重投及非法范围的原有对照。
- [ ] 复跑本节测试，确认命中 1 项并通过。再跑下方对照，单独核查本任务的实现和测试差异。按任务暂存，避免把下一任务仍失败的测试带入提交。

## 验收

- [ ] 运行对照并核对实际测试名和数量，新增回归与原有行为都要通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- process_plugin_proxy:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked --manifest-path sdk/Cargo.toml -p crawler-process-plugin-sdk -- --test-threads=4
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
diff --git a/crates/api/tests/process_plugin_proxy.rs b/crates/api/tests/process_plugin_proxy.rs
--- a/crates/api/tests/process_plugin_proxy.rs
+++ b/crates/api/tests/process_plugin_proxy.rs
@@ -2525,3 +2525,77 @@
     );
     env.state.plugins().process_supervisor().stop_all().await;
 }
+
+#[tokio::test]
+async fn review_5ea_ack_id() {
+    let env = ProxyEnv::new().await;
+    env.install_with_refresh_grant(true).await;
+    let id = "batch 2";
+    df_emit(
+        &env,
+        json!({"action_id":id,"kind":"library_refresh","paths":["/unmatched/series-a"]}),
+    )
+    .await;
+    let receipt = env
+        .state
+        .store()
+        .get_action_receipt(PLUGIN_ID, id)
+        .unwrap()
+        .unwrap();
+    assert_eq!(
+        receipt.outcome,
+        store::plugins::PluginActionOutcome::Applied
+    );
+    let pending =
+        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
+            .await
+            .unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(pending, 0, "accepted action still pending after Ack");
+}
+
+#[tokio::test]
+async fn review_5ea_refresh_write_retry() {
+    let env = ProxyEnv::new().await;
+    let root = env.dir.path().join("library");
+    let show = root.join("Series");
+    std::fs::create_dir_all(&show).unwrap();
+    let store = env.state.store();
+    let lib = store
+        .create_library(
+            MediaKind::Tv,
+            "Test",
+            &[root.to_str().unwrap()],
+            "everyone",
+            false,
+            &[],
+        )
+        .unwrap();
+    env.install_with_refresh_grant(true).await;
+    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
+    db.execute_batch("CREATE TRIGGER fail_df BEFORE INSERT ON plugin_refresh_actions WHEN NEW.action_id='df-replay' BEGIN SELECT RAISE(ABORT,'injected IO failure'); END;").unwrap();
+    df_emit(
+        &env,
+        json!({"action_id":"df-replay","kind":"library_refresh","paths":[show.join("Movie.strm")]}),
+    )
+    .await;
+    let initial = store.get_action_receipt(PLUGIN_ID, "df-replay").unwrap();
+    assert!(
+        store
+            .scan_operations_for_library(&lib.id)
+            .unwrap()
+            .is_empty()
+    );
+    db.execute_batch("DROP TRIGGER fail_df").unwrap();
+    let _ = api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
+        .await
+        .unwrap();
+    let receipt = store.get_action_receipt(PLUGIN_ID, "df-replay").unwrap();
+    let scans = store.scan_operations_for_library(&lib.id).unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(
+        (initial.is_none(), receipt.map(|r| r.outcome), scans.len()),
+        (true, Some(store::plugins::PluginActionOutcome::Applied), 1),
+        "initial={initial:?}"
+    );
+}
```

</details>
