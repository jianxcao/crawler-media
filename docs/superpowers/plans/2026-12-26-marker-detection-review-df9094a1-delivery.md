# 上传来源、定向扫描与 Jellyfin 播放 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 保证插件上传、转换和扫描始终作用于选定文件和目录，并让省略会话 ID 的在播客户端正确结算。

**Architecture:** 先在发布事务中确定文件及根目录，把来源身份带到动作执行时核实。扫描在 Library 库内记录幂等接收结果。播放只复用经过核实的活动绑定。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、Cargo 集成测试。

**Spec:** [ADR-0014](../../adr/0014-process-plugin-runtime.md#L45)、[多根事件约定](../../plugins/process-plugins.md#L363)、[动作协议](../../plugins/process-plugins.md#L385)、[ADR-0005](../../adr/0005-jellyfin-compatible-playback.md)。

## Global Constraints

- 审查基线 `origin/main@92eab65f`，目标 `feat/marker-detection@df9094a1`。以下均为待实施步骤。项目尚未上线，直接更新模型、初始化结构与调用方，不加升级或兼容层。
- 读使用目标库读池，写使用单库唯一 writer。事务内复查版本和准入。不得嵌套 writer，不持锁跨异步等待、网络或文件 IO，不假定跨库原子提交。
- 插件不使用密钥。不引入签名、信任库、配置 secrets 或端点委托密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查及宿主管理的 Site 凭据隔离。
- 默认媒体信息 worker 和远程读取并发各 1，可调 1–8。间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 使用可运行本地子进程与回环监听的环境。测试在现有公开入口断言行为，使用临时数据库与本机夹具，不接真实下载器或网盘。普通测试最多同时运行两组，最终全量统一执行一次。

## 工作范围

任务 1 和 2 共用 Transfer 发布事件，先落实身份字段，再处理根目录。任务 3 独立修复进度结算。任务 4 和 5 共同负责扫描范围与幂等。下列五项均已复现。建议的协议字段和根目录空路径语义需与 SDK 和示例同步。

## 复现准备

修改的测试模块为 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)、[`crates/api/tests/process_plugin_proxy.rs`](../../../crates/api/tests/process_plugin_proxy.rs)、[`crates/api/tests/jellyfin/event_sources.rs`](../../../crates/api/tests/jellyfin/event_sources.rs)。末尾附录含 5 个在独立副本实际运行过的诊断。审查时用本提交 Cargo 产物和 `rustc --test` 编译这些模块，合并套件只加载相关模块。以下供未来实施时在仓库根目录提取一次。先检查再应用，已有补丁时跳过。其他标明静态审查的任务需先补写用例。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-df9094a1-delivery.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error -
extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 旧上传结果能删除已经重新入库的新版本

**Files:** [`crates/api/src/strm_transition.rs:21`](../../../crates/api/src/strm_transition.rs#L21)、[`crates/api/src/strm_transition.rs:207`](../../../crates/api/src/strm_transition.rs#L207)、[`crates/api/src/plugins/process/action_consumer.rs:63`](../../../crates/api/src/plugins/process/action_consumer.rs#L63)、[`sdk/crawler-process-plugin-sdk/src/protocol.rs:74`](../../../sdk/crawler-process-plugin-sdk/src/protocol.rs#L74)、[`crates/api/src/plugins/event_builders.rs:147`](../../../crates/api/src/plugins/event_builders.rs#L147)、[`crates/store/src/library_write/strm_transition.rs:228`](../../../crates/store/src/library_write/strm_transition.rs#L228)。

**Interfaces:** 在 `transfer.completed`、`ReplaceWithStrmAction` 和 `ReplaceWithStrmRequest` 携带 `file_id`、`file_revision`、`source_version`。宿主解析成 `domain::LedgerId` 和 `domain::FileVersion`。上传前证据来自发布的原文件。

**实测**　先针对 A 构造上传请求，再用同大小 B 换片，通过 `replace_file_source` 提交新版本。旧请求返回 `Applied`，B 文件消失，账本再次推进并生成 STRM。上轮的磁盘校验能挡住未经扫描的换片，这里磁盘和数据库都已经是 B，查出的 B 被用作了旧请求的预期版本。

- [ ] 先运行 `review_df_rescanned_source`。当前四项为 `(false,false,false,true)`，目标为 `(true,true,true,false)`，依次表示返回冲突、B 内容不变、版本不变、STRM 存在。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_df_rescanned_source --test-threads=4
```

- [ ] 给附录测试在换片前构造的请求加入 A 的预期身份。先加 `rescanned_upload_action_rejected` 走 SDK 真实队列，核对回执为 Rejected，无删除待办和路径重写。补测异 file_id、不同 revision、缺身份及未提供长度。
- [ ] 在实际发布事务确定最终 revision 和来源后填入事件，避免提前使用保留行的临时版本。插件原样回传。若有非事件上传入口，先由宿主返回当前来源快照供上传绑定，禁止动作完成时回填。同步修改 [协议示例](../../plugins/process-plugins.md#L397)、SDK、测试夹具和所有 Rust 请求构造处。
- [ ] 新转换在写临时文件前校验 `lookup.file.file_id == expected_id && lookup.file.version == expected_version`，任一不符返回 Conflict。继续用同一已打开文件校验磁盘身份，写事务使用请求携带的原版本进行条件更新，失败时只清理本次创建的对象。
- [ ] 已转换的重放先查已提交回执。若只完成了 Library 事务，必须核对同一 file_id、原版本到当前目标版本的转换记录和等价 URL，才可返回 Duplicate。补测回执失败后的重放仍只有一行 Transfer，不能把不同源的同 URL 当成同一转换。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

### Task 2 · P1 · 多根同名文件会让上传事件指向另一根

**Files:** [`crates/api/src/watch_ledger.rs:423`](../../../crates/api/src/watch_ledger.rs#L423)、[`crates/api/src/claim/publication.rs:266`](../../../crates/api/src/claim/publication.rs#L266)、[`crates/api/src/worker/transfer/recorder.rs:105`](../../../crates/api/src/worker/transfer/recorder.rs#L105)、[`crates/api/src/plugins/event_builders.rs:135`](../../../crates/api/src/plugins/event_builders.rs#L135)、[`crates/api/src/plugins/process/event_delivery.rs:129`](../../../crates/api/src/plugins/process/event_delivery.rs#L129)。

**Interfaces:** 用 `TransferSource` 聚合任务 1 的身份及 `library_id`、`root_id`、`relative_path`。事件生产者统一从发布行和该次配置生成，投递器不重新猜测根。

**实测**　A、B 两根均有 `Demo.mkv`。向 Library outbox 写入明确指定 B 的事件，经本地插件实际接收后，`local_path` 指向 A。生产路径还会在裁剪相对路径时丢失根标识。投递端按第一个存在的路径重新赋值。实测止于误投递，未执行真实上传。

- [ ] 先运行 `review_df_two_roots_event`。目标是插件接收 B 的原 root_id 和完整路径，测试当前得到 `root-a/Demo.mkv`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_df_two_roots_event --test-threads=4
```

- [ ] 增加 `watch_transfer_binds_published_root`，由 Watch、认领、订阅整理三条发布入口产生事件。让两根文件同名异内容，重排根顺序后重投，断言仍绑定 B。禁用 B 后不能转向 A。
- [ ] 从已确认的路径归属拿到唯一启用根，先按该根生成相对路径，再将 root_id 与来源同事务放入 outbox。对多根缺少归属、目标移出根及来源已改变的情况停止生成上传指令，留下可诊断原因。
- [ ] 投递只查事件所属 Library 的指定根，校验来源版本及相对路径，去掉遍历 `exists()` 的选择逻辑。读池阶段只取快照，锁外做必要的磁盘核对。未获对应 `library:read` 的收件方不得得到绝对路径。同步更新 [事件示例](../../plugins/process-plugins.md#L350)。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

### Task 3 · P1 · 省略 PlaySessionId 的客户端在 STRM 转换后无法提交进度和停止

**Files:** [`crates/api/src/media_server_provider/playback.rs:102`](../../../crates/api/src/media_server_provider/playback.rs#L102)、[`crates/api/src/media_server_provider/playback.rs:411`](../../../crates/api/src/media_server_provider/playback.rs#L411)、[`crates/api/src/media_server_provider/stream_binding.rs:77`](../../../crates/api/src/media_server_provider/stream_binding.rs#L77)、[`crates/store/src/playback/strm_session.rs:83`](../../../crates/store/src/playback/strm_session.rs#L83)。

**Interfaces:** 复用 `Store::active_strm_local_source(user_id, device_id, play_session_id)` 及 `resolve_active_strm_local_entry`。仅对 Progress、Stopped 在缺少显式 ID 时查当前绑定。

**实测**　只携带原 MediaSourceId 的 Playing 正常记录 1 秒。转换明确延迟删除。随后发送 3 秒 Progress 和 5 秒 Stopped，进度停留在 1 秒，活动会话未关闭，历史为零。普通来源匹配失败后，函数在查找隐式会话前直接返回。显式会话的原回归通过。

- [ ] 先运行 `review_df_implicit_session`。核对 `(进度毫秒, 会话已关闭, 续播毫秒, 历史条数)`，当前 `(1000,false,1000,0)`，预期 `(3000,true,5000,1)`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test jellyfin -- review_df_implicit_session --test-threads=4
```

- [ ] 在同一 Jellyfin 模块补测 `implicit_stop_never_borrows_another_session`。另一设备、已撤销用户、过期代次、明确传错 ID、同媒体另一集和普通换片均不能写进度。两台设备的最后一台停止后才允许清理。
- [ ] 显式 ID 始终优先，明确无效时直接拒绝。仅缺失 ID 的后续事件可按用户和设备读取已有活动行，核对客户端声明的旧源、条目、单元、时间线和代次，取得原绑定 ID 后进入现有 STRM 特例。不得重新签发会话或选当前首选源。
- [ ] 在写事务复核仍为同一活动会话、库和设备可用。续播绑定当前转换结果，停止只写一次历史。驱动实际删除队列确认原视频最终能清，保留显式会话、无来源事件和播放器等待测试。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

### Task 4 · P2 · 指定 root_id 但省略相对路径会扩大到全库扫描

**Files:** [`crates/api/src/plugins/process/action_consumer/refresh_targets.rs:291`](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L291)、[`crates/api/src/plugins/process/action_consumer/refresh_targets.rs:320`](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L320)、[`crates/api/src/plugins/process/action_consumer/refresh_targets.rs:360`](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L360)、[`crates/store/src/scan_operations.rs:94`](../../../crates/store/src/scan_operations.rs#L94)、[`sdk/crawler-process-plugin-sdk/src/protocol.rs:87`](../../../sdk/crawler-process-plugin-sdk/src/protocol.rs#L87)。

**Interfaces:** `LibraryRefreshAction` 的根级请求建议以 `targets = vec![selected_root]` 表达。只有明确整库请求才可产生空 targets。

**实测**　对双根库只指定第二个 root_id，宿主接受并返回 Applied，实际扫描为 `Full`、目标为空。代码验证了根存在，随后在 `has_rels=false` 分支丢弃它。现有文档没有明确这一组合的语义，建议按指定根扫描。

- [ ] 先运行 `review_df_refresh_selected_root`。预期 `is_full_scope()==false` 且仅有目标 B，当前为 `(true,[])`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_df_refresh_selected_root --test-threads=4
```

- [ ] 增加 `root_refresh_matrix`，覆盖只指定库、指定根、指定子目录、根离线、根不属于该库、同时提交两套路径参数。明确库级请求保留整库行为，矛盾参数直接拒绝。
- [ ] 显式根无子路径时用根本身作为候选，沿用 `resolve_scan_target_dir` 及可用性判定。离线则保留 pending，不向扫描器传空向量。提交时复核根及配置版本，根改变时重新解析或拒绝。
- [ ] 在 [动作约定](../../plugins/process-plugins.md#L414) 与 SDK 文档中写清库、根和相对路径的区分。验证管理员只选 B 时没有对 A 的扫描意图。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

### Task 5 · P2 · 回执丢失后重投相同动作会再次发起扫描

**Files:** [`crates/api/src/plugins/process/action_consumer.rs:162`](../../../crates/api/src/plugins/process/action_consumer.rs#L162)、[`crates/api/src/plugins/process/action_consumer/refresh_targets.rs:215`](../../../crates/api/src/plugins/process/action_consumer/refresh_targets.rs#L215)、[`crates/api/src/scan_operations.rs:158`](../../../crates/api/src/scan_operations.rs#L158)、[`crates/store/src/scan_operations/connection.rs:5`](../../../crates/store/src/scan_operations/connection.rs#L5)、[`crates/store/src/scan_operations.rs:320`](../../../crates/store/src/scan_operations.rs#L320)、[`crates/store/src/schema/v1/library.sql:1`](../../../crates/store/src/schema/v1/library.sql#L1)。

**Interfaces:** 新增 `enqueue_plugin_refresh_once`，在 Library 写事务内以插件、动作 ID、Library ID 幂等接收，保存目标摘要和 scan_operation_id。新表建议命名 `plugin_scan_acceptances`。

**实测**　原回执故障测试用未匹配路径，不产生真实扫描。换为已匹配目录并让 App 回执插入失败，解除故障后重投，得到两条扫描。活动任务合并也会增加 dirty_rev，造成额外一轮。内存互斥只能防并发进入。

- [ ] 先运行 `review_df_refresh_replay`。要求恢复后得到 Applied，扫描数量和已有 dirty_rev 不变。隔离运行观察到 `(2,0)`，目标 `(1,0)`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_df_refresh_replay --test-threads=4
```

- [ ] 补写 `replay_during_active_scan_preserves_dirty_revision` 和 `multi_library_refresh_resumes_unaccepted_only`。用门闩稳定保持首轮扫描活动，或使第二库准入临时繁忙。重投同一 ID 不推进第一库，再发全新 ID 则必须推进。
- [ ] 保留动作 ID 到实际入队，合并同一库内的目录并固定目标摘要。把扫描合并或创建与接收记录放在同一个 Library 事务内。相同动作复用已接收结果，即使扫描已结束也不能重开。不同参数复用同一 ID 要报冲突。
- [ ] 多库逐库提交，全部有接收证据再写 App 回执，按已存回执 ACK。若某库忙、正在临时重配或 App 写失败，保留未完成部分。清理接收记录前确保动作重放仍能由持久回执拦住。正常独立事件仍走原有 dirty_rev 机制。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

## 验收

- [ ] 在本方案各任务完成后执行以下对照。新增回归和原有用例均应通过，禁止通过跳过失败场景或放宽时限解决。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test jellyfin -- strm_transition:: process_plugin_proxy:: event_sources:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked --manifest-path sdk/Cargo.toml -p crawler-process-plugin-sdk -- --test-threads=4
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
diff --git a/crates/api/tests/strm_transition.rs b/crates/api/tests/strm_transition.rs
--- a/crates/api/tests/strm_transition.rs
+++ b/crates/api/tests/strm_transition.rs
@@ -926,3 +926,56 @@
         "rollback deleted a different STRM"
     );
 }
+
+#[tokio::test]
+async fn review_df_rescanned_source() {
+    let fix = PresenceFixture::new();
+    let rel = "Rescan/Changed.mkv";
+    let (lib_id, id, path, _, size) = seed_local_movie(&fix, rel, false);
+    let db = fix.state.store();
+    let a = db
+        .resolve_strm_transition_target(lib_id, None, rel)
+        .unwrap();
+    let req = ReplaceWithStrmRequest {
+        library_id: lib_id,
+        root_id: None,
+        relative_path: rel.into(),
+        strm_url: STRM_URL.into(),
+        delete_local: true,
+        expected_size_bytes: Some(size),
+    };
+    let bytes = vec![0x51; size as usize];
+    let temp = path.with_extension("new");
+    std::fs::write(&temp, &bytes).unwrap();
+    std::fs::rename(temp, &path).unwrap();
+    let obs = library::observe_source(&path).unwrap();
+    let scope = store::library_write::WriteScope {
+        library_id: lib_id,
+        config_revision: a.config_revision,
+    };
+    let b = db
+        .replace_file_source(&scope, id, &a.file.version, &obs, 5000)
+        .unwrap();
+    assert_ne!(a.file.version, b);
+    assert_eq!(
+        db.resolve_strm_transition_target(lib_id, None, rel)
+            .unwrap()
+            .file
+            .version,
+        b
+    );
+    let result = replace_with_strm(&fix.state, req).await;
+    let current = db
+        .resolve_strm_transition_target(lib_id, None, rel)
+        .unwrap();
+    assert_eq!(
+        (
+            matches!(result, Err(ReplaceWithStrmError::Conflict(_))),
+            std::fs::read(&path).ok() == Some(bytes),
+            current.file.version == b,
+            path.with_extension("strm").exists()
+        ),
+        (true, true, true, false),
+        "{result:?}"
+    );
+}
diff --git a/crates/api/tests/process_plugin_proxy.rs b/crates/api/tests/process_plugin_proxy.rs
--- a/crates/api/tests/process_plugin_proxy.rs
+++ b/crates/api/tests/process_plugin_proxy.rs
@@ -1654,3 +1654,212 @@
     assert_eq!(three, 0);
     env.state.plugins().process_supervisor().stop_all().await;
 }
+
+async fn df_emit(env: &ProxyEnv, action: Value) {
+    let (st, _, _) = env
+        .send_raw(
+            Request::post(format!(
+                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
+            ))
+            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+            .header("content-type", "application/json")
+            .body(Body::from(action.to_string()))
+            .unwrap(),
+        )
+        .await;
+    assert!(st.is_success());
+    assert_eq!(
+        api::plugins::process::action_consumer::drain_pending_actions(&env.state, PLUGIN_ID)
+            .await
+            .unwrap(),
+        1
+    );
+}
+
+#[tokio::test]
+async fn review_df_refresh_replay() {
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
+        store::plugins::PluginActionOutcome::Applied
+    );
+    assert_eq!((after.len(), after[0].dirty_rev), (1, initial[0].dirty_rev));
+}
+
+#[tokio::test]
+async fn review_df_refresh_selected_root() {
+    let env = ProxyEnv::new().await;
+    let a = env.dir.path().join("root-a");
+    let b = env.dir.path().join("root-b");
+    for root in [&a, &b] {
+        std::fs::create_dir_all(root).unwrap();
+    }
+    let store = env.state.store();
+    let lib = store
+        .create_library(
+            MediaKind::Tv,
+            "Test",
+            &[a.to_str().unwrap(), b.to_str().unwrap()],
+            "everyone",
+            false,
+            &[],
+        )
+        .unwrap();
+    let b_id = store
+        .list_library_roots()
+        .unwrap()
+        .into_iter()
+        .find(|r| r.path == b)
+        .unwrap()
+        .id;
+    env.install_with_refresh_grant(true).await;
+    df_emit(
+        &env,
+        json!({"action_id":"df-root","kind":"library_refresh","library_id":lib.id,"root_id":b_id}),
+    )
+    .await;
+    let scans = store.scan_operations_for_library(&lib.id).unwrap();
+    let receipt = store
+        .get_action_receipt(PLUGIN_ID, "df-root")
+        .unwrap()
+        .unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(
+        receipt.outcome,
+        store::plugins::PluginActionOutcome::Applied
+    );
+    assert_eq!(
+        (scans[0].is_full_scope(), scans[0].targets.clone()),
+        (false, vec![b])
+    );
+}
+
+#[tokio::test]
+async fn review_df_two_roots_event() {
+    let env = ProxyEnv::new().await;
+    let a = env.dir.path().join("root-a");
+    let b = env.dir.path().join("root-b");
+    for root in [&a, &b] {
+        std::fs::create_dir_all(root).unwrap();
+        std::fs::write(root.join("Demo.mkv"), root.to_str().unwrap()).unwrap();
+    }
+    let store = env.state.store();
+    let lib = store
+        .create_library(
+            MediaKind::Movie,
+            "Test",
+            &[a.to_str().unwrap(), b.to_str().unwrap()],
+            "everyone",
+            false,
+            &[],
+        )
+        .unwrap();
+    let b_id = store
+        .list_library_roots()
+        .unwrap()
+        .into_iter()
+        .find(|r| r.path == b)
+        .unwrap()
+        .id;
+    env.install_with_refresh_grant(true).await;
+    let media_id = domain::MediaId::new();
+    let make_transfer_ev =
+        |id: &str, lib: &str, rel: &str, ts: i64| store::plugin_events::EmitOutboxEventInput {
+            event_id: id.into(),
+            schema_version: 1,
+            event_domain: "transfer".into(),
+            event_kind: "transfer.completed".into(),
+            entity_type: "media".into(),
+            entity_id: media_id.to_string(),
+            entity_sequence: None,
+            entity_revision: 1,
+            cause_id: format!("transfer:{id}"),
+            subject: "system".into(),
+            site_id: None,
+            subscribe_id: None,
+            library_id: Some(lib.into()),
+            handles_json: serde_json::to_string(&[media_id.to_string()]).unwrap(),
+            payload_json: json!({
+                "media_id": media_id.to_string(),
+                "library_id": lib,
+                "relative_path": rel, "root_id": b_id,
+                "file_count": 1,
+                "total_bytes": 100,
+                "is_strm": false,
+            })
+            .to_string(),
+            occurred_at: ts,
+            created_at: ts,
+        };
+    let ev_a = make_transfer_ev("evt-df", &lib.id, "Demo.mkv", 1_700_000_000_000);
+    store
+        .emit_outbox_event(store::plugin_events::OutboxDb::Library, &ev_a)
+        .unwrap();
+    let _ = api::drain_plugin_events_for_test(&env.state, 1_700_000_000_100).await;
+    let _ = api::drain_plugin_events_for_test(&env.state, 1_700_000_000_200).await;
+
+    let (_, _, bevents) = env
+        .send_raw(
+            Request::builder()
+                .method("GET")
+                .uri(format!(
+                    "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/events"
+                ))
+                .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+                .body(Body::empty())
+                .expect("events"),
+        )
+        .await;
+    let events_val: Value = serde_json::from_slice(&bevents).expect("events json");
+    let events_arr = events_val.as_array().expect("events array");
+    env.state.plugins().process_supervisor().stop_all().await;
+    let event = events_arr
+        .iter()
+        .find(|v| v["event_id"] == "evt-df")
+        .unwrap();
+    assert_eq!(event["local_path"], json!(b.join("Demo.mkv")));
+    assert_eq!(event["root_id"], b_id);
+}
diff --git a/crates/api/tests/jellyfin/event_sources.rs b/crates/api/tests/jellyfin/event_sources.rs
--- a/crates/api/tests/jellyfin/event_sources.rs
+++ b/crates/api/tests/jellyfin/event_sources.rs
@@ -771,3 +771,83 @@
     );
     assert_eq!(bytes.as_ref(), b"0123");
 }
+
+#[tokio::test]
+async fn review_df_implicit_session() {
+    let f = Fixture::new();
+    let info = f.info("").await;
+    let source = info["MediaSources"][0]["Id"].as_str().unwrap();
+    f.event("", "/Sessions/Playing", Some(source), None, 10_000_000)
+        .await;
+    assert_eq!(f.state().0.unwrap().position_ms, 1_000);
+    let path = f._tmp.path().join("matrix.mkv");
+    let entry = f
+        .store
+        .file_coverage_by_path(&path.display().to_string())
+        .unwrap()
+        .unwrap();
+    let state = ApiState::new(
+        Store::open(f._tmp.path().join("data")).unwrap(),
+        "admin-token".into(),
+        RegistrySnapshot::builtin().unwrap(),
+        Arc::new(NoFetch),
+        Arc::new(MemoryDownloader::new(f._tmp.path().join("stage"))),
+    )
+    .unwrap();
+    let outcome = api::strm_transition::replace_with_strm(
+        &state,
+        api::strm_transition::ReplaceWithStrmRequest {
+            library_id: entry.file.library_id,
+            root_id: Some(
+                f.store
+                    .list_library_roots()
+                    .unwrap()
+                    .into_iter()
+                    .find(|root| root.path == f._tmp.path())
+                    .unwrap()
+                    .id,
+            ),
+            relative_path: "matrix.mkv".into(),
+            strm_url: "https://example.invalid/play/review".into(),
+            delete_local: true,
+            expected_size_bytes: Some(16),
+        },
+    )
+    .await
+    .unwrap();
+    assert!(matches!(
+        outcome,
+        api::strm_transition::ReplaceWithStrmOutcome::Applied {
+            deferred_local_deletion: true,
+            ..
+        }
+    ));
+    assert!(path.exists());
+    f.event(
+        "",
+        "/Sessions/Playing/Progress",
+        Some(source),
+        None,
+        30_000_000,
+    )
+    .await;
+    let progress = f.state().1.unwrap().position_ms;
+    f.event(
+        "",
+        "/Sessions/Playing/Stopped",
+        Some(source),
+        None,
+        50_000_000,
+    )
+    .await;
+    let (active, unit, logs) = f.state();
+    assert_eq!(
+        (
+            progress,
+            active.is_none(),
+            unit.unwrap().position_ms,
+            logs.len()
+        ),
+        (3_000, true, 5_000, 1)
+    );
+}
```

</details>
