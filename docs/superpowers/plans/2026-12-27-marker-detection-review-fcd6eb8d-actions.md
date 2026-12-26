# 进程插件 SDK 动作入队与实时投递一致性 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 同一待确认 action_id 只能对应一个动作。冲突请求向调用方返回错误，待处理列表与 SSE 订阅者始终看到同一内容。

**Architecture:** 由 ActionStore 原子判断首次插入、相同重放与冲突，ActionHub 只广播实际插入的动作。保留宿主按插件与动作 ID 记录回执的协议。

**Tech Stack:** Rust 2024、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/adr/0014-process-plugin-runtime.md`](../../../docs/adr/0014-process-plugin-runtime.md)、[`docs/plugins/process-plugins.md`](../../../docs/plugins/process-plugins.md)。

## Global Constraints

- 审查范围 `origin/main@92eab65f...feat/marker-detection@fcd6eb8d`。以下均为待实施步骤。项目未上线，直接更新初始定义和调用方，不做数据迁移或兼容层。
- 通过对应读池读取，每库仅一个 writer，写事务内复核版本、所有权和准入。禁止嵌套 writer 或持锁跨异步等待、网络与文件 IO。跨库按可重放步骤处理。
- 插件不使用密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查和宿主管理的 Site 凭据隔离。
- 媒体信息 worker 和远程读取并发默认各 1，可调 1–8，读取间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 在支持本机子进程和回环监听的环境执行，普通测试最多同时两组。全部测试采用本地临时夹具。SDK 副本使用 Cargo 直接运行。下文用仓库正式测试入口执行。

## Review Focus

1. 待确认 ID 相同但路径或动作类型不同，明确拒绝且不广播。
2. 内容完全一致的重复投递是幂等成功，不移动分页游标。
3. 并发写入时只有一个内容能成功成为待确认动作。
4. 断线后可从待处理页读回首次动作，落库失败时不得发送事件。
5. 宿主只执行首次动作，按 ID 确认后正确清除它，重复回执不产生第二次副作用。

---

## 复现准备

- [ ] 在仓库根目录执行一次以下命令，加入附录中 1 项已复现的诊断。若已应用，跳过此步。每个任务先运行对应测试，确认失败在描述的行为断言。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-fcd6eb8d-actions.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P2 · 相同 ID 的动作冲突时，实时事件和待处理列表内容不同

**Files:** [`sdk/crawler-process-plugin-sdk/src/actions.rs:30`](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L30)、[`sdk/crawler-process-plugin-sdk/src/actions.rs:57`](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L57)、[`sdk/crawler-process-plugin-sdk/src/actions.rs:63`](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L63)、[`sdk/crawler-process-plugin-sdk/src/actions.rs:148`](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L148)、[`sdk/crawler-process-plugin-sdk/src/actions.rs:211`](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L211)、[`sdk/crawler-process-plugin-sdk/src/lib.rs`](../../../sdk/crawler-process-plugin-sdk/src/lib.rs)、[`sdk/process-fixture/src/main.rs`](../../../sdk/process-fixture/src/main.rs)、[`crates/api/src/plugins/process/action_consumer.rs:250`](../../../crates/api/src/plugins/process/action_consumer.rs#L250)、[`crates/api/src/plugins/process/action_consumer.rs:288`](../../../crates/api/src/plugins/process/action_consumer.rs#L288)。测试见 [`sdk/crawler-process-plugin-sdk/tests/sdk_roundtrip.rs`](../../../sdk/crawler-process-plugin-sdk/tests/sdk_roundtrip.rs)。

**Interfaces:** 定义 `pub enum EnqueueOutcome { Inserted(PluginAction), Duplicate }`。将 `ActionStore::try_push(&self, action: PluginAction) -> Result<EnqueueOutcome, String>` 设为必需方法。`ActionHub::try_enqueue` 保持 `Result<(), String>`，同 ID 内容不同返回可辨识的冲突错误。

**实测**　通过真实 SDK Unix socket 先排入 pending-1 对应的 /library/A，再建立 SSE 连接并提交同 ID 的 /library/B。第二次调用返回成功，SSE 收到 B，pending 仍为 A。宿主按插件和 ID 查询回执，若先处理 B，确认时可能移除 A。本次实测覆盖 SDK 投递差异，宿主副作用由后续集成测试验证。

- [ ] 检查附录 `review_fcd_conflicting_enqueue` 的前置条件，运行以下命令。预期命中 1 项并重现上述结果。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked --manifest-path sdk/Cargo.toml -p crawler-process-plugin-sdk --test sdk_roundtrip -- review_fcd_conflicting_enqueue --test-threads=4
```

- [ ] 在单次队列临界区内按 action_id 查找，对完整 PluginAction 做相等比较。没有记录时分配 seq、保存原动作并返回 Inserted。相同动作返回 Duplicate。其余情况返回冲突错误，不修改原记录、序号或顺序。保留非法 ID 校验，错误消息不打印原始路径或地址。
- [ ] 移除无返回值的 push 和会吞错的默认实现。自定义持久化实现要求在一次事务中判定并写入，提交后才返回 Inserted。更新 SDK 导出、示例、process-fixture 和所有 enqueue 调用方，使调用方显式处理失败。不得采用先查 pending_page 再写的做法。
- [ ] ActionHub 在锁释放后仅对 `EnqueueOutcome::Inserted(stored)` 执行 `self.tx.send(stored)`。Duplicate 成功返回，冲突和存储错误原样向上传递。没有订阅者时仍保留待确认记录。只对同一待确认 ID 去重，不引入无限增长的已确认集合。
- [ ] 补测重点 1–4。使用两条不同路径并发提交，断言唯一成功内容与 pending、SSE 相符。重复与冲突后发一条全新 ID 作为事件边界，验证下一帧就是新动作，避免靠等待超时判断没有错误帧。再覆盖同 ID 改类型、分页、断线重连和写入失败。
- [ ] 在宿主代理套件补重点 5。通过夹具模拟 SSE 与轮询交错，核验最终触发的 Library 路径、持久回执和待确认页面。保持原有权限拒绝、临时错误不确认以及回执重放语义。不能通过忽略冲突错误或扩大宿主重试次数掩盖问题。
- [ ] 复跑本节命令确认 1 项通过。核对下方相关对照，审查差异后按任务暂存实现及测试，避免包含其他未通过的用例。

## 验收

- [ ] 本方案全部任务完成后运行以下对照。新旧用例都应通过，核对过滤条件命中实际测试。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked --manifest-path sdk/Cargo.toml -p crawler-process-plugin-sdk -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked --manifest-path sdk/Cargo.toml -p process-fixture -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- process_plugin_proxy:: --test-threads=4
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
diff --git a/sdk/crawler-process-plugin-sdk/tests/sdk_roundtrip.rs b/sdk/crawler-process-plugin-sdk/tests/sdk_roundtrip.rs
--- a/sdk/crawler-process-plugin-sdk/tests/sdk_roundtrip.rs
+++ b/sdk/crawler-process-plugin-sdk/tests/sdk_roundtrip.rs
@@ -157,3 +157,51 @@
     let collected = resp.into_body().collect().await.unwrap().to_bytes();
     String::from_utf8(collected.to_vec()).unwrap()
 }
+
+#[tokio::test]
+async fn review_fcd_conflicting_enqueue() {
+    let tmp = tempfile::tempdir().unwrap();
+    let sock = tmp.path().join("actions.sock");
+    let hub = ActionHub::default();
+    let action = |path: &str| PluginAction::LibraryRefresh(LibraryRefreshAction {
+        action_id: "pending-1".into(),
+        paths: vec![path.into()],
+        ..Default::default()
+    });
+    hub.try_enqueue(action("/library/A")).unwrap();
+    let router = hub.router();
+    let target = ListenTarget::Unix(sock.clone());
+    let (tx, rx) = oneshot::channel::<()>();
+    let server = tokio::spawn(async move {
+        serve_with_shutdown(&target, router, async { let _ = rx.await; }).await.unwrap();
+    });
+    for _ in 0..50 {
+        if sock.exists() { break; }
+        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
+    }
+    let stream = UnixStream::connect(&sock).await.unwrap();
+    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
+    let driver = tokio::spawn(conn);
+    let req = hyper::Request::get("/actions/stream")
+        .header("host", "localhost")
+        .body(Full::new(Bytes::new())).unwrap();
+    let mut body = sender.send_request(req).await.unwrap().into_body();
+    let second = hub.try_enqueue(action("/library/B"));
+    let mut delivered = String::new();
+    if second.is_ok() {
+        tokio::time::timeout(std::time::Duration::from_secs(2), async {
+            while !delivered.contains("\n\n") {
+                let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
+                delivered.push_str(&String::from_utf8_lossy(&frame));
+            }
+        }).await.unwrap();
+    }
+    let pending = hub.pending(10);
+    drop(body);
+    drop(sender);
+    driver.abort();
+    let _ = tx.send(());
+    server.await.unwrap();
+    assert_eq!(pending, vec![action("/library/A")]);
+    assert!(second.is_err(), "pending=A, second accepted, SSE={delivered}");
+}
```

</details>
