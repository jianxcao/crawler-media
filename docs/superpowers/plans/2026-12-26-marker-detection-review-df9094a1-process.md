# 进程插件的私有目录、卸载结算与启动校验 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 确保跨实例互斥覆盖清理全程，操作状态反映实际磁盘结果，每次启动都匹配已授权包。

**Architecture:** 让启动、重置、卸载和恢复共用稳定的目录占用凭据。App 库持久化待清理阶段，锁外完成文件操作后再条件结算。把摘要校验放到每次实际拉起前。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、Cargo 集成测试。

**Spec:** [ADR-0014](../../adr/0014-process-plugin-runtime.md#L53)、[目录清理顺序](../../plugins/process-plugins.md#L255)、[启动与保活](../../plugins/process-plugins.md#L284)、[管理 API](../../plugins/ui-and-api.md#L234)。

## Global Constraints

- 审查基线 `origin/main@92eab65f`，目标 `feat/marker-detection@df9094a1`。以下均为待实施步骤。项目尚未上线，直接更新模型、初始化结构与调用方，不加升级或兼容层。
- 读使用目标库读池，写使用单库唯一 writer。事务内复查版本和准入。不得嵌套 writer，不持锁跨异步等待、网络或文件 IO，不假定跨库原子提交。
- 插件不使用密钥。不引入签名、信任库、配置 secrets 或端点委托密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查及宿主管理的 Site 凭据隔离。
- 默认媒体信息 worker 和远程读取并发各 1，可调 1–8。间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 使用可运行本地子进程与回环监听的环境。测试在现有公开入口断言行为，使用临时数据库与本机夹具，不接真实下载器或网盘。普通测试最多同时运行两组，最终全量统一执行一次。

## 工作范围

前两项在临时目录复现。第三项为启动循环静态审查结果，尚未做运行时故障注入。先统一目录占用规则，再修复卸载记录。测试使用仓库 SDK 夹具，不能触碰实际插件目录。

## 复现准备

修改的测试模块为 [`crates/api/tests/process_plugin_supervisor.rs`](../../../crates/api/tests/process_plugin_supervisor.rs)。末尾附录含 2 个在独立副本实际运行过的诊断。审查时用本提交 Cargo 产物和 `rustc --test` 编译这些模块，合并套件只加载相关模块。以下供未来实施时在仓库根目录提取一次。先检查再应用，已有补丁时跳过。其他标明静态审查的任务需先补写用例。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-df9094a1-process.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error -
extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 私有目录已有独占使用者，另一个清理请求仍可删除它

**Files:** [`crates/api/src/plugins/process/supervisor/runner.rs:106`](../../../crates/api/src/plugins/process/supervisor/runner.rs#L106)、[`crates/api/src/plugins/process/supervisor/runner.rs:241`](../../../crates/api/src/plugins/process/supervisor/runner.rs#L241)、[`crates/api/src/plugins/process/lifecycle.rs:400`](../../../crates/api/src/plugins/process/lifecycle.rs#L400)、[`crates/api/src/plugins/state_reset_ops.rs:526`](../../../crates/api/src/plugins/state_reset_ops.rs#L526)、[`crates/api/src/plugins/state_reset_ops.rs:560`](../../../crates/api/src/plugins/state_reset_ops.rs#L560)、[`crates/api/src/plugins/process/mod.rs:141`](../../../crates/api/src/plugins/process/mod.rs#L141)。

**Interfaces:** 新增 `crates/api/src/plugins/process/directory_lease.rs`。实现 `try_claim_directory(data_dir: &Path, plugin_id: &str) -> Result<Option<DirectoryLease>, ProcessError>`。区分被占用、成功、IO 失败。只在进程内持有短临界区，跨进程生命周期由独占文件描述符代表。

**实测**　在测试插件的 `.process.lock` 上取得与运行器相同的独占占用，执行已明确授权的全量重置。HTTP 202、`succeeded`，哨兵文件被删除。运行器只在启动侧判断占用，清理只停止当前实例所知的进程。锁文件也在被清目录内，路径被删除重建后可以指向另一个 inode。该用例模拟了占用状态，没有启动两台生产实例。

- [ ] 先运行 `review_df_reset_busy_directory`。持有占用期间应保留哨兵、不得完成操作。当前报 `deleted while locked 202 Accepted`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_df_reset_busy_directory --test-threads=4
```

- [ ] 在改造前补 `two_supervisors_cannot_purge_active_directory`，用同一临时数据目录的两个管理器制造 A 已就绪、B 等待接管的状态。让 B 执行重置、卸载和恢复，断言 A 的数据、进程和 UDS 均未被改动。A 退出后只执行一次清理。
- [ ] 将占用文件移到同一宿主数据目录下稳定的 `plugins/locks/<plugin_id>.lock`，不随私有数据清除而删除。启动、前台清理和启动恢复走同一个入口。同步更新附录测试占用的路径，避免测试继续锁住一个已弃用的文件。
- [ ] 先停止并回收本实例的目标进程。清理执行器在阻塞线程取得独占凭据，复核操作 ID、插件代次与禁用状态，清理完成后释放。被占用或 IO 失败时留在可恢复阶段，并给管理员明确状态。`dir.exists()` 会吞掉读取错误，改为仅将明确 NotFound 视为已清理。
- [ ] 在 `recover_staged_state_reset_purge` 移除直接递归删除。所有入口共用检查，避免恢复抢先完成。不得持数据库 writer、注册表或异步互斥锁等待另一进程。按 Site 重置仍只清除相应 KV/blob。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

### Task 2 · P1 · 卸载清理失败后，同一请求重放却返回已经成功删除

**Files:** [`crates/api/src/plugins/lifecycle_ops.rs:538`](../../../crates/api/src/plugins/lifecycle_ops.rs#L538)、[`crates/api/src/plugins/lifecycle_ops.rs:608`](../../../crates/api/src/plugins/lifecycle_ops.rs#L608)、[`crates/api/src/plugins/lifecycle_ops.rs:747`](../../../crates/api/src/plugins/lifecycle_ops.rs#L747)、[`crates/api/src/plugins/recovery.rs:701`](../../../crates/api/src/plugins/recovery.rs#L701)、[`crates/api/src/plugins/recovery.rs:724`](../../../crates/api/src/plugins/recovery.rs#L724)、[`crates/api/src/plugins/state_reset_ops.rs:237`](../../../crates/api/src/plugins/state_reset_ops.rs#L237)。

**Interfaces:** 复用现有 staged operation 和 claim。增加 `uninstall-purge-pending` 阶段，记录目标插件、已确认的安装代次和清理授权。`private_data_removed` 表示实际完成结果，不能直接复制 `remove_private_data` 请求字段。

**实测**　用普通临时文件占据预期目录位置，令目录清理稳定失败。首次请求返回 409 和 `plugin.private_purge_failed`。Store 却已记录 Succeeded，使用完全相同的幂等键重试返回 202、`private_data_removed=true`，磁盘对象仍在。恢复函数也在完成 App 卸载后直接结算，未做同样的文件清理。

- [ ] 先运行 `review_df_uninstall_retry`。断言清理失败且对象仍在时，数据库和重放响应都不得报已删除。必须用固定请求头，现有 `post_json` 会追加随机 UUID。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_df_uninstall_retry --test-threads=4
```

- [ ] 增加 `uninstall_recovers_after_each_purge_boundary`，分别在清理授权已保存、磁盘已清理、最终结算前退出并重开服务。覆盖同一幂等键并发、未选择清数据及同 ID 重新安装。恢复不得清空新一代私有数据。
- [ ] 让 App 事务验证授权并保存待处理阶段，继续保留阻止同 ID 新安装和重新启动的有效操作。需要清理时先停机，使用任务 1 的独占入口处理目录。清理失败保留 claim 可续期或重新领取的证据，不提前写终态，也不重复消费授权。
- [ ] 清理完成后用同一操作 ID、期望 revision、插件代次和 claim 条件，在短事务内完成卸载与成功结算。若文件已清理而事务失败，恢复时按相同证据继续。未要求清理的卸载维持原数据和 `private_data_removed=false`。
- [ ] 将前台和 `recovery.rs` 收敛到同一阶段处理器。先修复故障并重试，再核对幂等查询、磁盘结果、注册表和任务绑定清理一致。禁止仅修改 HTTP 返回值掩盖数据库中的提前成功。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

### Task 3 · P1 · 自动重启路径没有重新校验已授权的插件二进制

**Files:** [`crates/api/src/plugins/process/supervisor.rs:243`](../../../crates/api/src/plugins/process/supervisor.rs#L243)、[`crates/api/src/plugins/process/supervisor/runner.rs:34`](../../../crates/api/src/plugins/process/supervisor/runner.rs#L34)、[`crates/api/src/plugins/process/supervisor/runner.rs:106`](../../../crates/api/src/plugins/process/supervisor/runner.rs#L106)、[`crates/api/src/plugins/process/supervisor/runner.rs:132`](../../../crates/api/src/plugins/process/supervisor/runner.rs#L132)、[`crates/api/src/plugins/process/supervisor/runner.rs:199`](../../../crates/api/src/plugins/process/supervisor/runner.rs#L199)、[`crates/api/src/plugins/process/lifecycle.rs:68`](../../../crates/api/src/plugins/process/lifecycle.rs#L68)。

**Interfaces:** 复用 `verify_and_prepare_binary` 和 `verify_active_process_trust`。在每次实际启动之前以当前插件、包和二进制摘要、授权、启用状态、代次及租约共同决定准入。

**静态审查**　`start_plugin` 只在进入后台循环前校验一次。异常退出后退避，循环重新按路径创建子进程，没有再次核对文件。首次校验到取得目录占用之间也能存在等待窗口。[启动规则](../../plugins/process-plugins.md#L289) 要求启动时复核摘要与权限。此项未做替换后二次启动实验。

- [ ] 先补写并运行 `review_df_restart_digest`。此项须先在 `process_plugin_supervisor.rs` 增加同名测试再执行，零命中无效。只在临时夹具使用无效测试文件模拟安装内容损坏，要求在尝试启动前报告摘要不匹配。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_df_restart_digest --test-threads=4
```

- [ ] 为测试夹具增加受控的正常退出信号。首次 Ready 后让夹具退出，退避期间将测试目录内的二进制替换为无效数据。断言结果为明确的摘要不匹配，无新 Ready、无自动重试风暴。另测未改变文件时可正常恢复和退避中撤销授权时停止。
- [ ] 将最终校验置于取得目录使用权之后、实际拉起之前，每轮都执行。通过读池取得该代当前授权，锁外复核二进制摘要与权限，随后重新检查 owner 和 stop 标志。对失效代次或授权立即停止，摘要不符发出明确诊断，只有暂时资源错误才按原退避处理。
- [ ] 显式启动、自动重试、人工重启和接管都使用同一判定，不扩大插件权限，不增加密钥。确保耗时文件读取离开 Tokio 执行线程，等待者能收到失败原因。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

## 验收

- [ ] 在本方案各任务完成后执行以下对照。新增回归和原有用例均应通过，禁止通过跳过失败场景或放宽时限解决。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test instance_lease_starvation -- process_plugin_supervisor:: state_reset standby_instance heartbeat_survives --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_3 --test api_suite_4 -- plugin_p1c_operations:: plugin_p1c_recovery:: --test-threads=4
```

- [ ] 所有计划实施完成后在仓库根目录统一执行以下检查，全量只跑一次。最后按任务分开提交已验证的代码和测试，开发方案保留本地，不提交、不推送。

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
@@ -999,3 +999,77 @@
     assert!(!socket.exists());
     assert_eq!(owner.status(PLUGIN_ID).state, ProcessPluginState::Stopped);
 }
+
+#[tokio::test]
+async fn review_df_uninstall_retry() {
+    let env = TestEnv::new().await;
+    let (pkg, _, _) = build_process_fixture_package();
+    let installed = env.install_fixture(&pkg).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
+    std::fs::write(&dir, b"purge failure").unwrap();
+    let url = format!("/api/v1/plugins/{PLUGIN_ID}/uninstall");
+    let version = format!("\"{rev}\"");
+    let request = json!({"remove_private_data":true});
+    let send = || {
+        env.send(
+            Request::post(&url)
+                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+                .header("if-match", &version)
+                .header("idempotency-key", "df-uninstall-repeat")
+                .header("content-type", "application/json")
+                .body(Body::from(request.to_string()))
+                .unwrap(),
+        )
+    };
+    let (first, err) = send().await;
+    assert_eq!(first, StatusCode::CONFLICT, "{err}");
+    assert_eq!(err["error"]["code"], "plugin.private_purge_failed", "{err}");
+    let ops = env
+        .state
+        .store()
+        .list_plugin_operations_admin(Some(PLUGIN_ID), None, None, Some(20))
+        .unwrap();
+    let uninstall = ops.items.iter().find(|op| op.kind == "uninstall").unwrap();
+    let (status, replay) = send().await;
+    assert!(dir.exists());
+    assert_ne!(
+        uninstall.state,
+        store::plugins::PluginOperationState::Succeeded,
+        "unexpected replay {status} {replay}"
+    );
+}
+
+#[tokio::test]
+async fn review_df_reset_busy_directory() {
+    let env = TestEnv::new().await;
+    let (pkg, _, _) = build_process_fixture_package();
+    let installed = env.install_fixture(&pkg).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(&dir).unwrap();
+    let sentinel = dir.join("state.db");
+    std::fs::write(&sentinel, b"owned").unwrap();
+    let owner = std::fs::File::create(dir.join(".process.lock")).unwrap();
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
+    let remains = sentinel.exists();
+    drop(owner);
+    assert!(remains, "deleted while locked {status} {body}");
+}
```

</details>
