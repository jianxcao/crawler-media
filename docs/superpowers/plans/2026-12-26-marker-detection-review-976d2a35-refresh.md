# 插件刷新动作的幂等与队列调度 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让已接收的刷新动作在目录变化后仍可准确对账，并使离线根目录的积压不阻塞在线目录。

**Architecture:** 使用原始动作身份识别重放，在 Library 事务中冻结首次接收的扫描范围。SDK 与宿主共同支持有界分页，对账跨轮向前推进，SSE 提供实时提醒。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、Cargo 集成测试。

**Spec:** [process-plugins.md:389](../../../docs/plugins/process-plugins.md#L389)、[process-plugins.md:432](../../../docs/plugins/process-plugins.md#L432)、[0014-process-plugin-runtime.md](../../../docs/adr/0014-process-plugin-runtime.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@976d2a35`。以下为待实施方案。项目未上线，直接调整初始结构和全部调用方，无旧版本兼容、数据迁移或过渡接口。
- 读走对应的只读池，写使用单库唯一 writer。事务内复核版本、租约与准入。不得嵌套 writer，不持锁跨异步等待、网络或文件 IO，不依赖跨库原子提交。
- 插件不使用密钥。保留包及资产 SHA-256、管理员鉴权、按包授权、权限和宿主管理的 Site 凭据隔离。
- 媒体信息 worker 和远程读取并发默认各 1，范围 1–8。间隔默认 500 ms，范围 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 下文的代码片段说明关键判定或接口。末尾附录为完整测试补丁，使用独立副本与目标提交的 Cargo 产物通过 `rustc --test` 验证。命令在仓库根目录运行，普通测试最多同时执行两组，允许本机进程和回环监听，使用本地夹具。

## 复现准备

- [ ] 执行一次下列命令，提取并加入此方案的 2 个回归用例。若已加入则跳过。实现前只运行对应测试，先确认失败与描述一致。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-976d2a35-refresh.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P2 · 同一动作在目录删除后被判冲突

**Files:** [action_consumer.rs:159](../../../crates/api/src/plugins/process/action_consumer.rs#L159)、[refresh_targets.rs:48](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L48)、[refresh_targets.rs:160](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L160)、[refresh_targets.rs:398](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L398)、[plugin_refresh.rs:10](../../../crates/api/src/scan_operations/plugin_refresh.rs#L10)、[connection.rs:23](../../../crates/store/src/scan_operations/connection.rs#L23)、[library.sql:585](../../../crates/store/src/schema/v1/library.sql#L585)。测试见 [process_plugin_proxy.rs](../../../crates/api/tests/process_plugin_proxy.rs)。

**Interfaces:** 保留 `PluginScanAcceptanceResult::{Accepted, Replayed, Conflict}`。建议为刷新动作新增 `refresh_request_digest(library_id: Option<&str>, root_id: Option<&str>, relative_paths: &[String], paths: &[String]) -> [u8; 32]`，摘要与已解析目标摘要分开存储。

**实测**　扫描 `Series/Movie.strm`，Library 已接受，故障注入令 App 回执写入失败。删除空目录 Series 后原样重投，宿主将目标重新解析成上级根，返回 `Rejected / conflicting library_refresh replay targets`。原动作实际已经创建扫描。现有测试只覆盖目录不变的情况。

- [ ] 从附录加入 `review_976_replay_after_delete`，先执行下方命令。预期命中 1 项，在上述行为断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_976_replay_after_delete --test-threads=4
```

- [ ] 对合法输入按模式、明确的 Library 与根 ID、原始路径列表构建摘要。路径列表排序、去重，字段带类型和长度以区分空值及不同边界。不得依赖文件是否存在、当前目录或路径的有损字符转换。保留原目标摘要供具体扫描操作检查。

```rust
let mut rels = relative_paths.to_vec();
rels.sort();
rels.dedup();
let mut absolute = paths.to_vec();
absolute.sort();
absolute.dedup();
```

- [ ] 在 Library 初始结构中新增以 `(plugin_id, action_id)` 为键的刷新接收记录，保存请求摘要、首次接受的 Library 列表和回执所需字段。保留逐库 `plugin_scan_acceptances`。在 App 回执缺失时通过读池查询，已接收且摘要相同的动作直接补写原结果，不再重新解析磁盘、创建扫描或推进 dirty_rev。不同请求复用 ID 返回冲突。
- [ ] 首次接收时在锁外解析路径、检查所有授权和目录可用性。将逐库调用合并为一个 Library 事务，对每库复核 scope_signature、可用状态和根归属，在同一事务内接收全部扫描并写入原动作记录。提取已有 `enqueue_plugin_refresh_once` 的事务内逻辑，避免嵌套 writer。冲突或瞬时失败时全量回滚，提交后再唤醒扫描。
- [ ] App 回执与 Ack 顺序不变。补测目录新增、挂载消失、多个 Library 第二个失败、相同 ID 配不同原路径以及重复投递。相同请求只产生一次扫描，原始路径不同但恰好解析到同一目录也不能混同。保留原有按目标摘要判冲突的底层测试。
- [ ] 复跑本节命令并确认 1 项通过，按下方验收命令跑对照。单独检查本任务的实现与测试差异。

### Task 2 · P2 · 离线任务长期占满首页，后续在线任务得不到处理

**Files:** [action_consumer.rs:126](../../../crates/api/src/plugins/process/action_consumer.rs#L126)、[action_consumer.rs:482](../../../crates/api/src/plugins/process/action_consumer.rs#L482)、[action_consumer.rs:522](../../../crates/api/src/plugins/process/action_consumer.rs#L522)、[actions.rs:21](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L21)、[actions.rs:103](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L103)、[protocol.rs:130](../../../sdk/crawler-process-plugin-sdk/src/protocol.rs#L130)。测试见 [process_plugin_proxy.rs](../../../crates/api/tests/process_plugin_proxy.rs)。

**Interfaces:** 为 SDK `ActionStore` 增加稳定递增的入队序号，分页查询返回动作和可选下一游标。更新 `PendingActionsResponse`、`PendingActionsEnvelope`、`ActionHub` 和所有实现、测试与协议示例。游标按进程代次隔离，传输用不透明字符串。

**实测**　模拟订阅 SSE 前积压 51 个动作。前 50 个指向离线根，需保持未确认。第 51 个指向同库在线根。连续三轮 `drain_pending_actions` 后仍无在线任务回执，扫描为 0。宿主一直请求默认的前 50 条，SDK 的 SSE 只广播新消息。这个问题发生在启动对账、掉线积压等场景，实时 SSE 收到的新动作仍可能正常执行。

- [ ] 从附录加入 `review_976_offline_queue`，先执行下方命令。预期命中 1 项，在上述行为断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_976_offline_queue --test-threads=4
```

- [ ] 在 SDK 存储层按入队序号进行严格大于游标的查询，额外读一条判断是否有下一页。Ack 可以删除前页数据。禁止依赖按条数偏移或 action_id 字典序。内存实现和持久化示例都必须保证序号稳定，已删除游标对应记录也能继续。

```rust
pub struct PendingActionsResponse {
    pub items: Vec<PluginAction>,
    pub next_cursor: Option<String>,
}
```

- [ ] 宿主为每个活动插件维护本轮对账进度。每轮可处理两页，每页默认 50。请求第二页前只需第一页处理结束，无需全部成功。达到预算保留 next_cursor 到下一轮，到尾后从首页开始；进程代次变化、游标失效时清空。短暂 IO 失败保留未完成页。分页不持有锁跨 UDS 请求。
- [ ] 保留原有动作级并发保护、权限检查和提交后 Ack。用每插件单独的轮询所有权避免启动与周期轮询覆盖游标。对返回相同游标的异常页结束本轮并告警。公平性不能靠提高默认 limit 或提前确认离线任务来实现。
- [ ] 补测超过两页且前页全被阻塞、页间 Ack 删除记录、SSE 同时到达、掉线重连、插件重启以及离线根重新上线。确认后续可运行的动作最终执行，未就绪动作不丢失、恢复后仅触发一次扫描。同步修改 `docs/plugins/process-plugins.md` 的 pending 和重连对账约定。
- [ ] 复跑本节命令并确认 1 项通过，按下方验收命令跑对照。单独检查本任务的实现与测试差异。

## 验收

- [ ] 运行以下回归。新旧用例均须通过，确认过滤条件命中对应模块。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- process_plugin_proxy:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked --manifest-path sdk/Cargo.toml -p crawler-process-plugin-sdk -- --test-threads=4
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
diff --git a/crates/api/tests/process_plugin_proxy.rs b/crates/api/tests/process_plugin_proxy.rs
--- a/crates/api/tests/process_plugin_proxy.rs
+++ b/crates/api/tests/process_plugin_proxy.rs
@@ -2321,3 +2321,111 @@
     assert_eq!(ej["error"]["code"], "plugin.permission_denied");
     env.state.plugins().process_supervisor().stop_all().await;
 }
+
+#[tokio::test]
+async fn review_976_replay_after_delete() {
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
+    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
+    db.execute_batch("CREATE TRIGGER fail_df BEFORE INSERT ON plugin_action_receipts WHEN NEW.action_id='df-replay' BEGIN SELECT RAISE(ABORT,'injected IO failure'); END;").unwrap();
+    df_emit(
+        &env,
+        json!({"action_id":"df-replay","kind":"library_refresh","paths":[show.join("Movie.strm")]}),
+    )
+    .await;
+    assert!(
+        store
+            .get_action_receipt(PLUGIN_ID, "df-replay")
+            .unwrap()
+            .is_none()
+    );
+    let initial = store.scan_operations_for_library(&lib.id).unwrap();
+    assert_eq!(initial.len(), 1);
+    std::fs::remove_dir(&show).unwrap();
+    db.execute_batch("DROP TRIGGER fail_df").unwrap();
+    assert_eq!(
+        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
+            .await
+            .unwrap(),
+        1
+    );
+    let after = store.scan_operations_for_library(&lib.id).unwrap();
+    let receipt = store
+        .get_action_receipt(PLUGIN_ID, "df-replay")
+        .unwrap()
+        .unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(
+        receipt.outcome,
+        store::plugins::PluginActionOutcome::Applied,
+        "{:?}",
+        receipt.detail
+    );
+    assert_eq!((after.len(), after[0].dirty_rev), (1, initial[0].dirty_rev));
+}
+
+#[tokio::test]
+async fn review_976_offline_queue() {
+    use api::plugins::process::action_consumer::drain_pending_actions;
+    let env = ProxyEnv::new().await;
+    let offline = env.dir.path().join("offline");
+    let online = env.dir.path().join("online");
+    std::fs::create_dir_all(&offline).unwrap();
+    std::fs::create_dir_all(&online).unwrap();
+    let store = env.state.store();
+    let lib = store
+        .create_library(
+            MediaKind::Tv,
+            "Mixed",
+            &[offline.to_str().unwrap(), online.to_str().unwrap()],
+            "everyone",
+            false,
+            &[],
+        )
+        .unwrap();
+    env.install_with_refresh_grant(true).await;
+    std::fs::remove_dir(&offline).unwrap();
+    for n in 0..=50 {
+        let path = if n == 50 { &online } else { &offline };
+        let action = json!({"kind":"library_refresh", "action_id":format!("queued-{n}"),
+            "paths":[path.join(format!("show-{n}.strm"))]});
+        let (st, _, _) = env
+            .send_raw(
+                Request::post(format!(
+                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
+                ))
+                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+                .header("content-type", "application/json")
+                .body(Body::from(action.to_string()))
+                .unwrap(),
+            )
+            .await;
+        assert!(st.is_success());
+    }
+    for _ in 0..3 {
+        drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
+    }
+    let ready = store.get_action_receipt(PLUGIN_ID, "queued-50").unwrap();
+    let blocked = store.get_action_receipt(PLUGIN_ID, "queued-0").unwrap();
+    let scans = store.scan_operations_for_library(&lib.id).unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert!(blocked.is_none());
+    assert_eq!(
+        (ready.map(|r| r.outcome), scans.len()),
+        (Some(store::plugins::PluginActionOutcome::Applied), 1)
+    );
+}
```

</details>
