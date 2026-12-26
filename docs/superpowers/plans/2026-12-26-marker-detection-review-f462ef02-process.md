# 进程插件的数据范围、进程回收与动作回执 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 限制重置的清除范围，让进程生命周期服从实例租约，保证已确认的动作都有可查回执，离线库恢复后不漏扫。

**Architecture:** App 库保存授权范围和操作阶段，进程管理器为同一插件的停止请求提供共享完成结果。实例租约决定谁能启动进程，SSE 和轮询按动作 ID 协调执行。只有提交的回执才能发送给插件。

**Tech Stack:** Rust 2024、Tokio、Axum、Unix Domain Socket、SSE、SQLite、独立 Rust SDK 测试插件。

**Spec:** [ADR-0014](../../adr/0014-process-plugin-runtime.md#L53)、[只读实例与接管](../../plugins/process-plugins.md#L284)、[动作协议](../../plugins/process-plugins.md#L385)、[先记录后确认](../../plugins/process-plugins.md#L516)、[按范围重置](../../plugins/ui-and-api.md#L242)、[仓库测试约定](../../../AGENTS.md)。

## Global Constraints

- 基线为 `origin/main@92eab65f`，审查目标为 `feat/marker-detection@f462ef02`。本文只记录发现与后续实施步骤，不改变运行代码。项目尚未上线，直接调整当前模型和初始化 DDL，无升级、迁移、双读或兼容层。
- Rust 2024。SQLite 是唯一事实来源。读走目标库读池，写走该库唯一 writer。事务内复核版本，禁止嵌套 writer。锁不跨 `.await`、网络或文件 IO。跨库步骤按可重试方式设计。
- 在公开行为上先复现再改。生产 Rust 文件最多 800 行，单函数最多 120 行，测试文件最多 3000 行。复用已登记的测试模块。错误保留上下文并脱敏。
- 不引入插件签名、验签、密钥、信任库、配置 secrets 或端点委托密钥。保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查和宿主管理的 Site 凭据隔离。
- 通过仓库构建锁运行命令，普通构建最多两组，每组 `-j4`，测试 `--test-threads=4`。在允许回环监听和子进程的本机执行，使用临时 Library、本机夹具和注入的服务，不连接真实网盘或下载器。
- 子进程只使用宿主分配的 UDS 和私有数据目录。宿主不解析插件私有 SQLite，不引入云盘业务字段。正常停机必须等待子进程退出并回收。只读实例不得启动进程。
- 区分重置 KV/blob 与删除整个进程目录。后者可能包含所有站点的数据。任何需要清目录的动作都要先取得对应管理员授权和已停机证据。

## Review Focus

1. 任务 1。站点 A 的预览即使全为零，也不能清除站点 B 或私有数据库。
2. 任务 2。重启、卸载和慢退出重叠时，任何成功响应都必须符合进程已经回收的事实。
3. 任务 3。失锁时正在退避的插件不得复活，只读实例接管后只启动一个有效实例。
4. 任务 4。SSE 和轮询同时收到同一 ID，回执写入或确认响应丢失时必须可重放。
5. 任务 5。批次混合离线根、在线根、已删除文件和真正无匹配路径，不能确认未派发的工作或意外发起全库扫描。

---

## 文件职责和执行顺序

| 任务 | 负责模块 | 交付边界 |
| --- | --- | --- |
| 1 · P1 | `plugins/state_reset_ops` 和 `process/lifecycle` | 清除效果不超过管理员同意的范围 |
| 2 · P1 | `process/supervisor` 和管理入口 | 同一代进程只回收一次，所有等待者都看到真实结果 |
| 3 · P1 | `job_loop`、`main` 和 `process/lifecycle` | 可写实例接管和退出，依赖任务 2 |
| 4 · P2 | `process/action_consumer` 和 Store 回执 | 先提交终态，再按保存值确认 |
| 5 · P2 | `process/action_consumer` 和扫描准入 | 离线目标可恢复，复用任务 4 的重试语义 |
| 6 · P2 | 仓库构建包装器及两套集成夹具 | 干净检出也能直接测试，无预生成 SDK 产物依赖 |

任务 6 可以先独立完成。任务 1 和 2 共享清目录路径，合并后需重跑两组测试。任务 3 禁止新任务时，已启动的进程仍须能完成任务 2 的退出流程。

## 复现准备

进程用例先按任务 6 做一次干净检出对照。任务 6 完成前，任务 1–5 需先在本机运行 `python3 scripts/with-build-lock.py cargo build -j4 --locked --manifest-path sdk/Cargo.toml -p process-fixture`。

以下命令供实施时在干净的审查提交根目录运行一次。先核验再应用文末的测试补丁。若已应用，直接执行对应任务的测试命令。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-f462ef02-process.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error -
extract_review_tests | git apply --whitespace=error -
```

测试补丁修改以下文件。

- [`crates/api/tests/process_plugin_supervisor.rs:1`](../../../crates/api/tests/process_plugin_supervisor.rs#L1)
- [`crates/api/tests/process_plugin_proxy.rs:1`](../../../crates/api/tests/process_plugin_proxy.rs#L1)

### Task 1 · P1 · 只选一个 Site 重置却移除了整个插件私有目录

**Files:**
- 修改 [`crates/api/src/plugins/state_reset_ops.rs:31`](../../../crates/api/src/plugins/state_reset_ops.rs#L31)、[执行后清理](../../../crates/api/src/plugins/state_reset_ops.rs#L157) 和 [事务结算](../../../crates/api/src/plugins/state_reset_ops.rs#L296)，以及 [`crates/api/src/plugins/process/lifecycle.rs:393`](../../../crates/api/src/plugins/process/lifecycle.rs#L393)。
- 同步 [`crates/api/src/plugins/types.rs:547`](../../../crates/api/src/plugins/types.rs#L547)、[`crates/api/src/plugins/reauth.rs:397`](../../../crates/api/src/plugins/reauth.rs#L397)、[`crates/api/src/http/plugins/dto.rs:194`](../../../crates/api/src/http/plugins/dto.rs#L194) 和 [重置契约](../../plugins/ui-and-api.md#L242)。
- 测试 [`crates/api/tests/process_plugin_supervisor.rs:131`](../../../crates/api/tests/process_plugin_supervisor.rs#L131)、[`crates/api/tests/plugin_http_lifecycle_upgrade.rs:954`](../../../crates/api/tests/plugin_http_lifecycle_upgrade.rs#L954)、[`crates/api/tests/plugin_p1c_operations.rs:24`](../../../crates/api/tests/plugin_p1c_operations.rs#L24)。

**Interfaces:** 引入内部 `enum ResetExtent { SelectedScopes, AllManagedState, AllIncludingProcessData }`。重置准备和执行请求都增加显式的 `remove_private_data: bool`，预览返回相同字段，只有明确选择才允许清私有目录。该选项是建议增加的授权边界，当前接口尚无此选项。保持附录请求省略该字段时仅处理受管状态。只有全范围、process 类型且明确要求删除时生成第三种范围。范围决策参与 `ConsentPayload::StateReset` 和请求幂等摘要。

**实测与原因**

在已安装且禁用的夹具中放入独立的 `state.db`。仅选择一个有效 Site，预览显示 0 条 KV、0 条 blob。执行返回 HTTP 202 和 `succeeded`，文件却不存在。前面的预览和 SQL 使用选中的 scopes，最后无条件调用 `purge_process_plugin_data_dir`，递归清目录且忽略错误。夹具使用哨兵文件，未触碰真实插件数据。

- [ ] 运行 `review_f462_scoped_reset_preserves_private_dir`。修复前可见 `file still exists=false`。预期文件原样存在，所选范围重置成功。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_scoped_reset --test-threads=4
```

- [ ] 增加 `site_reset_leaves_other_scopes_and_config`，在 A、B 各写一组 KV/blob，核对预览只计 A，执行后 B、配置和进程目录原样保留。增加 `private_purge_requires_matching_consent`，预览后改变范围或删除选项必须拒绝，不能复用局部 consent 扩大清理。增加 `private_purge_failure_is_not_success`，文件清理失败不能返回成功，恢复后不重复清空 KV。
- [ ] 先把 `security_scopes` 非空请求限定为 `SelectedScopes`。局部请求带 `remove_private_data=true` 时在准备和执行阶段都拒绝。常规全量只清受管 KV/blob。全量清私有目录时在预览明确提示包含全插件数据，核对主体、包、插件 revision、状态 revision、范围摘要和重认证。沿用仅禁用且排空后允许的规则。
- [ ] 只为第三种范围保留待清理操作阶段。在短 App 事务内消费授权并保存阶段，锁外调用经任务 2 确认退出的清理流程，再用同一操作与代次条件提交终态。目录不存在可视为已清理，其他 IO 错误明确记录。恢复时从已确认阶段继续，不重做已完成的清空，不得清除重新安装产生的新目录。
- [ ] 检查所有 `purge_process_plugin_data_dir` 调用者，保证按范围重置不进入目录清理。保留卸载时 `remove_private_data` 的独立授权。复跑以下组，检查旧的受管状态重置、幂等和权限拒绝。全绿后归入 `fix(plugins): enforce the consented reset extent`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_3 --test api_suite_4 -- state_reset scoped_reset site_reset private_purge --test-threads=4
```

### Task 2 · P1 · 并发停止会在旧进程仍接受连接时报告成功

**Files:**
- 修改 [`crates/api/src/plugins/process/supervisor.rs:173`](../../../crates/api/src/plugins/process/supervisor.rs#L173)、[子进程退出](../../../crates/api/src/plugins/process/supervisor.rs#L490)、[`crates/api/src/http/plugins/process_admin.rs:233`](../../../crates/api/src/http/plugins/process_admin.rs#L233)、[`crates/api/src/plugins/lifecycle_ops.rs:703`](../../../crates/api/src/plugins/lifecycle_ops.rs#L703) 及 [卸载清理](../../../crates/api/src/plugins/lifecycle_ops.rs#L608)。
- 复查 [`crates/api/src/plugins/lifecycle_drain.rs:66`](../../../crates/api/src/plugins/lifecycle_drain.rs#L66) 和 [`crates/api/src/plugins/process/lifecycle.rs:393`](../../../crates/api/src/plugins/process/lifecycle.rs#L393)。测试 [`crates/api/tests/process_plugin_supervisor.rs:629`](../../../crates/api/tests/process_plugin_supervisor.rs#L629)，慢退出夹具放在 [`sdk/process-fixture/src/main.rs:25`](../../../sdk/process-fixture/src/main.rs#L25)。

**Interfaces:** 保持 `ProcessSupervisor::stop_plugin(&self, plugin_id: &str) -> Result<(), ProcessError>`。每个 `ManagedProcess` 持有内部 `watch::Sender<StopPhase>`，其中 `StopPhase` 为 `Running | Stopping | Reaped | Failed(String)`。内部停止状态不强制新增对外 API 枚举值。

**实测与原因**

对同一已就绪插件执行两个有序并发 stop。第二个返回成功时，旧 UDS 仍可建立连接。等待第一个完成后 socket 才消失。入口在等待任务前就从 map 删除记录，第二个请求把查不到当成已回收。由此推断并发卸载可能提前清目录，实际复现到的是提前成功和 socket 可连接。

- [ ] 运行 `review_f462_concurrent_stop_waits_for_socket_close`。当前 `(result.is_ok(), connect_ok)=(true,true)`，要求停止成功时旧连接入口已关闭。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_concurrent_stop --test-threads=4
```

- [ ] 增加 `restart_and_purge_wait_for_old_child`。夹具收到终止请求后用本机信号门闩延迟退出，同时发起重启和清数据卸载。观察旧 PID、UDS 和私有哨兵，回收前不得启动新 PID 或清目录。增加 `cancelled_stop_waiter_does_not_strand_reaper`，终止首个调用者后另一个等待者仍能获知真实结果。
- [ ] 在短临界区内先登记停止中，关闭新代理访问并唤醒 SSE 取消。保留该代入口。只让一个独立回收任务取得 JoinHandle，其他调用者订阅同一完成状态。先订阅再检查当前值，避免错过完成通知。调用者被取消时回收任务仍继续。
- [ ] 锁外通知退出、等待宽限期、必要时强制终止并执行 `wait`。回收失败要传出错误，禁止清除目录。确认旧进程及其 socket 已释放后，按 `Arc::ptr_eq` 或同等代次检查移除本代 map 项并广播结果，旧清理不能删除新进程 socket。
- [ ] 重启、禁用、卸载与清目录按插件 ID 互斥准入。互斥使用短时登记和拥有者令牌，调用链内部复用准入，不跨异步等待持锁。移除忽略 stop 错误的 `let _ =`，启动前复查启用状态、revision 和授权。冲突管理请求等待或返回明确冲突。
- [ ] 复跑以下组，要求并发等待完成、SSE 活动时仍能在现有时限内重启、卸载后没有残留 PID。全绿后归入 `fix(plugins): wait for shared process reaping before cleanup`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_concurrent_stop restart_and_purge cancelled_stop_waiter restart_with_active_sse process_plugin_trust_gate --test-threads=4
```

### Task 3 · P1 · 实例已失去写租约，原插件仍为 Ready 并接受请求

**Files:**
- 修改 [`crates/api/src/job_loop.rs:201`](../../../crates/api/src/job_loop.rs#L201)、[租约检查](../../../crates/api/src/job_loop.rs#L310)、[`crates/api/src/main.rs:421`](../../../crates/api/src/main.rs#L421) 和 [停机顺序](../../../crates/api/src/main.rs#L346)。
- 修改 [`crates/api/src/plugins/process/supervisor.rs:95`](../../../crates/api/src/plugins/process/supervisor.rs#L95) 和 [每次拉起子进程的入口](../../../crates/api/src/plugins/process/supervisor.rs#L339)、[`crates/api/src/plugins/process/lifecycle.rs:309`](../../../crates/api/src/plugins/process/lifecycle.rs#L309) 和 [启动恢复](../../../crates/api/src/plugins/process/lifecycle.rs#L371)。复用 [`crates/api/src/instance_lease.rs:47`](../../../crates/api/src/instance_lease.rs#L47) 的失效状态，联动 [`crates/api/src/plugins/process/action_consumer.rs:619`](../../../crates/api/src/plugins/process/action_consumer.rs#L619)。
- 测试 [`crates/api/tests/process_plugin_supervisor.rs:458`](../../../crates/api/tests/process_plugin_supervisor.rs#L458) 和 [`crates/api/tests/instance_lease_starvation.rs:107`](../../../crates/api/tests/instance_lease_starvation.rs#L107)。

**Interfaces:** 增加内部 `ProcessOwner`，保存宿主可写代次和对当前租约的弱引用。提供 `ProcessOwner::is_current(&self) -> bool`。`start_plugin` 和后台保活任务消费同一拥有者，任务 2 提供可等待的 `stop_all`。正常租约与原有显式多实例配置分开判断，引用失效不等于允许多实例。

**实测与原因**

使用真实夹具和临时实例锁模拟接管，等到 `JobLoopHandle::is_read_only()` 为真，给出 6 秒退出窗口，超过夹具 5 秒的排空配置。状态仍为 `Ready` 且 Unix socket 连接成功。失锁路径停止了通道和 Jobs，未停止插件，保活只检查起动时的布尔值。静态检查还发现，启动已启用插件只发生在 main 初始判断，备用实例取得锁后没有同一恢复步骤。

- [ ] 运行 `review_f462_lease_loss_stops_ready_plugin`。两个环境变量只缩短隔离测试的实例心跳与接管轮询，不修改探测并发或远程读取间隔。当前 `(Ready,true)`，目标 `(Stopped,false)`。

```sh
CRAWLER_MEDIA_LEASE_HEARTBEAT_MS=100 CRAWLER_MEDIA_LEASE_RETRY_MS=100 python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_lease_loss --test-threads=4
```

- [ ] 增加 `takeover_starts_only_enabled_authorized_plugins`，两个实例共享临时数据目录，备用实例最初只读，主实例主动退出后只有新实例的授权插件进入 Ready。增加 `lost_owner_cannot_respawn_from_backoff`，退避时交接，旧 PID 不复活，旧回收者不能删除新实例 UDS。
- [ ] 把首次和重新得锁的插件恢复统一到 `recover_startup_work` 完成后的同一入口。先恢复未决管理操作，再用读池读取 enabled 插件，逐一复查当前包授权和二进制摘要。移除 main 中重复的单次启动。对已经是本代且健康的进程幂等返回。
- [ ] 每次启动、退避结束、实际 spawn 前后及报告 Ready 前检查所属代次、租约是否有效、是否已进入 stopping。收到租约撤销时立即关闭新工作准入，停止动作订阅并唤醒管理器。避免仅在轮询间隔结束后清理。
- [ ] 正常停机时先撤销插件准入并等待回收，再释放实例租约。被动失锁时新持有者可能已经开始接管，同一数据目录和插件 ID 的 UDS 不能由旧实例无条件 unlink。为子进程生命周期保留独占的目录使用权，已占用时新持有者延期启动，释放时按进程代次和 socket 身份核对。禁止以“路径存在就删除”处理另一实例的 socket。
- [ ] 复跑上一条命令和以下对照。核对主动停止、接管、失锁退出、只读拒绝启动和心跳不饥饿。全绿后归入 `fix(plugins): bind process supervision to the active instance lease`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test instance_lease_starvation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- takeover_starts lost_owner process_plugin_refuses_spawn --test-threads=4
```

### Task 4 · P2 · 回执写入失败仍发送确认，插件永久移除未记账的动作

**Files:**
- 修改 [`crates/api/src/plugins/process/action_consumer.rs:124`](../../../crates/api/src/plugins/process/action_consumer.rs#L124)、[写入结果处理](../../../crates/api/src/plugins/process/action_consumer.rs#L176)、[流式接收](../../../crates/api/src/plugins/process/action_consumer.rs#L579) 和 [确认发送](../../../crates/api/src/plugins/process/action_consumer.rs#L668)。
- 复用 [`crates/store/src/plugins/action_receipts.rs:98`](../../../crates/store/src/plugins/action_receipts.rs#L98)，对照 [`sdk/crawler-process-plugin-sdk/src/actions.rs:47`](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L47)。测试 [`crates/api/tests/process_plugin_proxy.rs:239`](../../../crates/api/tests/process_plugin_proxy.rs#L239)。

**Interfaces:** 保持 `drain_pending_actions(&ApiState, &str) -> Result<usize, String>` 的返回值为本轮取到的动作数。新增 `ack_saved(sock: &Path, receipt: store::plugins::PluginActionReceiptRecord) -> Result<(), String>`。已有和新写入的回执统一走它。

**实测与原因**

临时 App 库只让目标回执插入失败。第一次取到动作且查不到回执，解除注入后第二次也取不到它，始终没有回执。`store_write` 的外层表示准入，内层表示 Store 执行结果，当前代码忽略内层错误，外层错误也继续发送确认。SDK 收到确认后从队列移除该 ID。

- [ ] 运行 `review_f462_receipt_must_commit_before_ack`。当前三次读取和第二次之后的回执为 `(1,0,None,0)`，预期 `(1,1,Some(Applied),0)`。注入错误的 SQL 只用于制造持久化故障，断言通过插件队列和公开 Store 读取完成。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_receipt --test-threads=4
```

- [ ] 增加 `receipt_busy_or_ack_loss_replays_saved_outcome`，分别模拟 App writer 准入失败和已提交后 ACK 通道中断。前者保留 pending，后者重发已存结论。增加 `sse_and_poll_converge_on_one_receipt`，同一 ID 同时抵达，最终只有一条回执、一条有效扫描或 Transfer 记录，插件队列最终为空。
- [ ] 两条消费路径共用短时的 `(plugin_id, action_id)` 登记表。获得拥有者令牌后复读回执和权限，重复任务跳过，完成、失败或取消都释放登记。锁只包住集合操作，不能跨 IO。重启后仍以数据库回执为准。
- [ ] 将写入结果改为以下结构。碰撞时 Store 已复读获胜的保存行，按该行的结果和详情发送。发生错误时保留 pending 并记录脱敏信息。

```rust
let saved = match store_write(state, move |store| store.record_action_receipt(&rec_input)).await {
    Ok(Ok(saved)) => saved,
    Ok(Err(error)) => {
        tracing::warn!(plugin_id, action_id, %error, "action receipt write failed");
        return;
    }
    Err(response) => {
        tracing::warn!(plugin_id, action_id, status = %response.status(), "action receipt busy");
        return;
    }
};
if let Err(error) = ack_saved(sock, saved).await {
    tracing::warn!(plugin_id, action_id, %error, "action ack pending");
}
```

- [ ] 保留已执行副作用的重放路径。若 Library 转换已提交，等价 URL 重放走 `Duplicate`。已经排入扫描的相同目标要合并或关联已接收的操作，不允许把 App 与 Library 当成原子事务。增加 `strm_receipt_retry_preserves_single_transfer`，验证回执恢复后只有一条 Transfer。
- [ ] 复跑本任务和下列对照。全绿后归入 `fix(plugins): acknowledge only committed action receipts`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_receipt receipt_busy sse_and_poll strm_receipt_retry process_plugin_proxy_security --test-threads=4
```

### Task 5 · P2 · 已配置的根目录临时离线被记成无匹配，恢复后漏扫

**Files:**
- 修改 [`crates/api/src/plugins/process/action_consumer.rs:314`](../../../crates/api/src/plugins/process/action_consumer.rs#L314)、[绝对路径分派](../../../crates/api/src/plugins/process/action_consumer.rs#L411) 和 [明确指定库的分派](../../../crates/api/src/plugins/process/action_consumer.rs#L535)。将解析逻辑拆到新增的 `crates/api/src/plugins/process/action_consumer/refresh_targets.rs`。
- 复用 [`crates/api/src/scan_operations.rs:158`](../../../crates/api/src/scan_operations.rs#L158)，测试 [`crates/api/tests/process_plugin_proxy.rs:1029`](../../../crates/api/tests/process_plugin_proxy.rs#L1029)。

**Interfaces:** 新增 `enum RefreshTarget { Unmatched, Directory(PathBuf), Unavailable(std::io::Error) }`。`resolve_scan_target_dir(root: &Path, candidate: &Path) -> RefreshTarget` 在阻塞线程运行。临时不可用由 `execute_library_refresh` 返回 `None`，交给任务 4 保持未确认。

**实测与原因**

配置一个 TV 根目录，再临时将整个根移开。推送该根下的文件后，宿主记录 `Applied / no matching library root for paths`。恢复根后没有待处理动作，也没有扫描。`is_dir()` 将不存在和 IO 故障都折叠为 false，匹配成功但无法访问的根被丢弃，最后与真正无匹配共用空目标分支。

- [ ] 运行 `review_f462_known_root_unavailable`。当前 `(无提前回执, 离线扫描数, 恢复后收到的动作数, 恢复后扫描数)=(false,0,0,0)`，要求 `(true,0,1,1)` 且扫描目标仅为 `Show` 子目录。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_known_root --test-threads=4
```

- [ ] 增加 `mixed_roots_wait_for_unavailable_target`，批次含在线根、离线根和未匹配路径，恢复后两库都应拿到正确目标且无重复。增加 `offline_explicit_target_never_widens_scan`，传 `library_id/root_id/relative_paths` 时离线不能退化成空目标全库扫描。保留已删除文件回退最近存在父目录的测试。
- [ ] 先按配置判定最长匹配根和归属并校验授权，之后才进行文件系统访问。区分完全不属于已配置根的路径、明确无权、临时离线。根本身缺失或不可读按临时错误保留动作，不能退回外层库。只有已确认根在线且子项不存在时才向上查找，遇到权限或 IO 异常停止查找。
- [ ] 明确指定库的非空相对目标要求消歧。所有匹配目标先分组、去重、检查准入，再调用 `ScanCoordinator::enqueue`。目录探查和同步排队移到阻塞线程，复查库配置、冻结及授权。部分库已派发时复用相同动作和目标的既有操作，剩余库全部接收后才能写成功。
- [ ] 复跑下列命令，验证原有最长匹配、无匹配、无权限、路径穿越与已删除文件场景。全绿后归入 `fix(plugins): retry refresh when a configured root is offline`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_known_root mixed_roots offline_explicit path_based_library_refresh --test-threads=4
```

### Task 6 · P2 · 新检出环境缺少 SDK 夹具，仓库默认测试命令失败

**Files:**
- 修改 [`scripts/with-build-lock.py:148`](../../../scripts/with-build-lock.py#L148) 和 [`scripts/test_with_build_lock.py:1`](../../../scripts/test_with_build_lock.py#L1)。对照 [`sdk/Cargo.toml:3`](../../../sdk/Cargo.toml#L3)、[`sdk/process-fixture/Cargo.toml:1`](../../../sdk/process-fixture/Cargo.toml#L1) 和 [API 套件登记](../../../crates/api/tests/api_suite_4.rs#L98)。
- 合并 [`crates/api/tests/process_plugin_supervisor.rs:31`](../../../crates/api/tests/process_plugin_supervisor.rs#L31) 与 [`crates/api/tests/process_plugin_proxy.rs:31`](../../../crates/api/tests/process_plugin_proxy.rs#L31) 的路径解析，放入新增的 `crates/api/tests/support/process_fixture.rs`。两个测试模块用 `#[path = "support/process_fixture.rs"]` 引用。

**Interfaces:** 构建包装器增加 `needs_process_fixture(command: list[str]) -> bool`。统一由测试辅助函数 `fixture_binary_path() -> PathBuf` 读取包装器传入的 `CM_TEST_PROCESS_FIXTURE` 绝对路径。在仓库约定的测试入口内自动准备夹具，不依赖开发者手动构建的 SDK 版本。

**实测与原因**

两个测试模块直接读 `sdk/target/debug/process-fixture`。SDK 属于独立 workspace，根套件编译不会生成该文件。隔离副本临时移开复制的二进制后，下列两项现有测试都在组包前报 `No such file or directory`。恢复同一个夹具后两项均通过。此问题还可能让本机测试使用过期 SDK。

- [ ] 使用无 `sdk/target` 的新检出副本，在应用附录补丁之前执行下列命令。核对失败位置是读取 process-fixture。不要删除开发工作区已有构建产物。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- process_plugin_trust_gate_spawn_socket_disable_and_uninstall path_based_library_refresh_matches_longest_root --test-threads=4
```

- [ ] 在 `scripts/test_with_build_lock.py` 加 `test_process_fixture_before_api_suite` 和 `test_fixture_failure_blocks_test_without_lock_leak`。用临时测试替身模拟 cargo，覆盖 API 套件、nextest、workspace、无关 crate、Web 与 SDK 自身构建。检查准备失败的退出码及后续任务能重新获取锁。模拟命令测试使用独立临时锁目录，避免与外层实际构建争用。
- [ ] 在已取得构建槽之后、macOS 编译与执行分流之前判断是否会运行 API 集成套件。只读 `--` 前的 Cargo 参数，处理 `-p api`、`--package api`、默认 workspace、`--workspace`、`--test api_suite_4` 和 nextest。过滤掉独立 SDK、其他 crate、明确不含该套件的命令、仅文档测试和仅编译。不要让 Web 或无关 Rust 用例触发 SDK 构建。
- [ ] 用包装器现有 `run_command` 在同一构建槽内顺序运行 `cargo build -j4 --locked --manifest-path sdk/Cargo.toml -p process-fixture --target-dir sdk/target`，传绝对路径并沿用已有 QoS、信号和失败传播逻辑。依赖 Cargo 增量判断新鲜度，不能只检查文件存在。不要递归调用包装器，不在集成测试进程内并发启动 cargo。测试读取路径失败应立即报告准备步骤和原因，不跳过。
- [ ] 不改生产二进制或生产依赖图。再次在干净检出执行第一条命令，两项都通过。改变隔离 SDK 的可观察行为后重跑，应读取新二进制。全绿后归入 `test(plugins): prepare the SDK fixture in the locked test runner`。

```sh
python3 scripts/with-build-lock.py python3 -m unittest discover -s scripts -p 'test_with_build_lock.py'
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- process_plugin_trust_gate_spawn_socket_disable_and_uninstall path_based_library_refresh_matches_longest_root --test-threads=4
```

## 合并验收

- [ ] 先运行本方案的对照组。检查过滤结果中每个预期用例都出现，所有新增断言通过，旧场景没有回归。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_3 --test api_suite_4 -- state_reset process_plugin_supervisor:: process_plugin_proxy:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test instance_lease_starvation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked --manifest-path sdk/Cargo.toml -p crawler-process-plugin-sdk -- --test-threads=4
```

- [ ] 全部方案实施完后，从仓库根目录统一跑一次最终检查。当前分支的 [`docs/plugins/process-plugins.md:449`](../../../docs/plugins/process-plugins.md#L449) 有两个尾随空格用于 Markdown 换行，分支差异检查会报错。若需清零，单独换成显式 `<br>`，保留渲染效果，勿混入功能修改。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

- [ ] 只在实施获得授权且验证通过后，按任务拆分提交对应代码和回归测试。开发方案留在本地，不提交、不推送。

## 附录 · 已执行的复现测试

审查时从 `f462ef02` 导出隔离副本，使用该提交的 Cargo 产物和 `rustc --test` 编译测试模块。合并套件只加载相关模块。附录保留 5 个新增诊断用例，均在目标断言处失败。下文补丁只针对已登记的测试文件。正文另列的扩展场景留待实施时编写。

<details>
<summary>展开仅含测试的补丁</summary>

```diff
diff --git a/crates/api/tests/process_plugin_supervisor.rs b/crates/api/tests/process_plugin_supervisor.rs
--- a/crates/api/tests/process_plugin_supervisor.rs
+++ b/crates/api/tests/process_plugin_supervisor.rs
@@ -630,6 +630,38 @@
     let env = TestEnv::new().await;
     let action_loop = api::plugins::process::action_consumer::spawn_action_loop(env.state.clone());

+    enable_for_review(&env).await;
+    let sup = env.state.plugins().process_supervisor().clone();
+    let pid_before = sup.status(PLUGIN_ID).pid;
+    assert!(pid_before.is_some());
+
+    // Give spawn_action_loop time to open SSE /actions/stream over UDS.
+    tokio::time::sleep(Duration::from_millis(400)).await;
+
+    let started = std::time::Instant::now();
+    let (sr, br) = env
+        .post_json(
+            &format!("/api/v1/plugins/{PLUGIN_ID}/process/restart"),
+            "\"0\"",
+            "restart-with-sse",
+            json!({}),
+        )
+        .await;
+    let elapsed = started.elapsed();
+
+    assert_eq!(sr, StatusCode::OK, "{br:?}");
+    assert_eq!(sup.status(PLUGIN_ID).state, ProcessPluginState::Ready);
+    assert_ne!(sup.status(PLUGIN_ID).pid, pid_before);
+    assert!(
+        elapsed < Duration::from_secs(3),
+        "restart with active SSE watcher took too long ({elapsed:?}); expected immediate SSE disconnect instead of waiting for drain timeout"
+    );
+
+    action_loop.abort();
+    sup.stop_all().await;
+}
+
+async fn enable_for_review(env: &TestEnv) {
     let (pkg, bin_sha, platform) = build_process_fixture_package();
     let installed = env.install_fixture(&pkg).await;
     let pkg_hash = installed["package_hash"]
@@ -673,31 +705,132 @@
     sup.wait_ready(PLUGIN_ID, Duration::from_secs(10))
         .await
         .expect("initial ready");
-    let pid_before = sup.status(PLUGIN_ID).pid;
-    assert!(pid_before.is_some());
-
-    // Give spawn_action_loop time to open SSE /actions/stream over UDS.
-    tokio::time::sleep(Duration::from_millis(400)).await;
-
-    let started = std::time::Instant::now();
-    let (sr, br) = env
-        .post_json(
-            &format!("/api/v1/plugins/{PLUGIN_ID}/process/restart"),
-            "\"0\"",
-            "restart-with-sse",
-            json!({}),
-        )
-        .await;
-    let elapsed = started.elapsed();
-
-    assert_eq!(sr, StatusCode::OK, "{br:?}");
-    assert_eq!(sup.status(PLUGIN_ID).state, ProcessPluginState::Ready);
-    assert_ne!(sup.status(PLUGIN_ID).pid, pid_before);
-    assert!(
-        elapsed < Duration::from_secs(3),
-        "restart with active SSE watcher took too long ({elapsed:?}); expected immediate SSE disconnect instead of waiting for drain timeout"
-    );
-
-    action_loop.abort();
+}
+
+async fn ready_for_review() -> TestEnv {
+    let env = TestEnv::new().await;
+    enable_for_review(&env).await;
+    env
+}
+
+#[tokio::test]
+async fn review_f462_scoped_reset_preserves_private_dir() {
+    let env = TestEnv::new().await;
+    let (pkg, _, _) = build_process_fixture_package();
+    let installed = env.install_fixture(&pkg).await;
+    let rev = installed["revision"].as_i64().unwrap();
+    let data_dir = plugin_data_dir(env.state.store().data_dir(), PLUGIN_ID);
+    std::fs::create_dir_all(&data_dir).unwrap();
+    let file = data_dir.join("state.db");
+    std::fs::write(&file, b"unrelated private state").unwrap();
+    let id = domain::SiteId::new();
+    env.state
+        .store()
+        .insert_site(&domain::Site {
+            id,
+            name: "Reset Site".into(),
+            url: "https://example.invalid/".into(),
+            profile_id: "demo".into(),
+            cookie: None,
+            api_key: None,
+            rss_url: None,
+            proxy: None,
+            rate_limit_per_minute: Some(12),
+            cdp_url: None,
+            downloader_id: None,
+            enabled: true,
+            maintenance_via: domain::MaintenanceVia::Http,
+            browser_search: false,
+            timezone: "UTC".into(),
+        })
+        .unwrap();
+    let scopes = json!([{"site_id":id}]);
+    let path = format!("/api/v1/plugins/{PLUGIN_ID}/state/reset");
+    let (st, prep) = env
+        .post_json(
+            &format!("{path}/prepare"),
+            "\"0\"",
+            "scope-review-prep",
+            json!({"security_scopes": scopes}),
+        )
+        .await;
+    assert_eq!(st, StatusCode::OK, "{prep}");
+    assert_eq!(prep["data"]["kv_entries"], 0, "{prep}");
+    assert_eq!(prep["data"]["blob_entries"], 0, "{prep}");
+    let tok = env.reauth("plugin:state-reset").await;
+    let (status, body) = env.post_json(&path, &format!("\"{rev}\""), "scope-review-exec", json!({
+        "security_scopes": scopes, "consent_token":prep["data"]["consent_token"],"reauth_token":tok
+    })).await;
+    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
+    assert_eq!(body["data"]["state"], "succeeded", "{body}");
+    assert_eq!(
+        std::fs::read(&file).ok(),
+        Some(b"unrelated private state".to_vec()),
+        "file still exists={}",
+        file.exists()
+    );
+}
+
+#[tokio::test]
+async fn review_f462_concurrent_stop_waits_for_socket_close() {
+    let env = ready_for_review().await;
+    let owner = env.state.plugins().process_supervisor().clone();
+    let socket = compute_socket_path(env.state.store().data_dir(), PLUGIN_ID);
+    assert!(socket.exists());
+    let (first, second) = tokio::join!(biased;
+        owner.stop_plugin(PLUGIN_ID),
+        async {
+            let result = owner.stop_plugin(PLUGIN_ID).await;
+            let still_accepts_connections = std::os::unix::net::UnixStream::connect(&socket).is_ok();
+            (result.is_ok(), still_accepts_connections)
+        },
+    );
+    first.unwrap();
+    assert!(!socket.exists());
+    assert_ne!(
+        second,
+        (true, true),
+        "a successful stop must wait until the previous process exits"
+    );
+}
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_f462_lease_loss_stops_ready_plugin() {
+    let env = ready_for_review().await;
+    let store = env.state.store();
+    let sup = env.state.plugins().process_supervisor().clone();
+    let handle = api::job_loop::spawn_job_loop_with(
+        env.state.clone(),
+        Duration::from_millis(100),
+        api::job_loop::unix_now,
+    );
+    assert!(!handle.is_read_only());
+    let socket = compute_socket_path(store.data_dir(), PLUGIN_ID);
+    assert!(socket.exists());
+    let now = api::job_loop::unix_now();
+    assert_eq!(
+        store
+            .try_acquire_instance_lock("next", now + 120, 60)
+            .unwrap(),
+        None
+    );
+    tokio::time::timeout(Duration::from_secs(30), async {
+        while !handle.is_read_only() {
+            tokio::time::sleep(Duration::from_millis(20)).await;
+        }
+    })
+    .await
+    .unwrap();
+    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
+    while socket.exists() && tokio::time::Instant::now() < deadline {
+        tokio::time::sleep(Duration::from_millis(25)).await;
+    }
+    let after = (
+        sup.status(PLUGIN_ID).state,
+        std::os::unix::net::UnixStream::connect(&socket).is_ok(),
+    );
     sup.stop_all().await;
-}
+    handle.shutdown().await.unwrap();
+    sup.stop_all().await;
+    assert_eq!(after, (ProcessPluginState::Stopped, false));
+}
diff --git a/crates/api/tests/process_plugin_proxy.rs b/crates/api/tests/process_plugin_proxy.rs
--- a/crates/api/tests/process_plugin_proxy.rs
+++ b/crates/api/tests/process_plugin_proxy.rs
@@ -237,6 +237,10 @@
     }

     async fn install_grant_and_enable(&self) {
+        self.install_with_refresh_grant(false).await;
+    }
+
+    async fn install_with_refresh_grant(&self, refresh: bool) {
         let pkg = build_fixture_pkg();
         let (sr, br) = self
             .post_json(
@@ -295,7 +299,7 @@
             .await;
         assert_eq!(sp, StatusCode::ACCEPTED, "{bp:?}");
         let p = &bp["data"]["result"];
-        let grants = json!([
+        let mut grants = json!([
             { "capability": "endpoints", "scope": "Global", "sensitive": false },
             { "capability": "endpoints:public", "scope": "Global", "sensitive": true },
             { "capability": "endpoints:external-redirect", "scope": "Global", "sensitive": true },
@@ -303,6 +307,11 @@
             { "capability": "command:library.replace-with-strm", "scope": "Global", "sensitive": true },
             { "capability": "library:read", "scope": "Global", "sensitive": false },
         ]);
+        if refresh {
+            grants.as_array_mut().unwrap().push(json!({
+                "capability": "command:library.refresh", "scope": "Global", "sensitive": false
+            }));
+        }
         let (si, bi) = self
             .post_json(
                 "/api/v1/plugin-installations",
@@ -1328,3 +1337,114 @@
         .stop_plugin(PLUGIN_ID)
         .await;
 }
+
+#[tokio::test]
+async fn review_f462_receipt_must_commit_before_ack() {
+    use api::plugins::process::action_consumer::drain_pending_actions;
+    let env = ProxyEnv::new().await;
+    env.install_with_refresh_grant(true).await;
+    let store = env.state.store();
+    let db = rusqlite::Connection::open(store.data_dir().join("app.db")).unwrap();
+    db.execute_batch(
+        "CREATE TRIGGER fail_review_receipt BEFORE INSERT ON plugin_action_receipts
+        WHEN NEW.action_id='act-review-ack' BEGIN SELECT RAISE(ABORT,'receipt write failed'); END;",
+    )
+    .unwrap();
+    let (st, _, _) = env
+        .send_raw(
+            Request::post(format!(
+                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
+            ))
+            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+            .header("content-type", "application/json")
+            .body(Body::from(
+                json!({"action_id":"act-review-ack","kind":"library_refresh",
+            "paths":["/tmp/not-a-library/clip.strm"]})
+                .to_string(),
+            ))
+            .unwrap(),
+        )
+        .await;
+    assert!(st.is_success());
+    let one = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
+    assert!(
+        store
+            .get_action_receipt(PLUGIN_ID, "act-review-ack")
+            .unwrap()
+            .is_none()
+    );
+    db.execute_batch("DROP TRIGGER fail_review_receipt")
+        .unwrap();
+    let two = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
+    let persisted = store
+        .get_action_receipt(PLUGIN_ID, "act-review-ack")
+        .unwrap();
+    let three = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(
+        (one, two, persisted.map(|r| r.outcome), three),
+        (1, 1, Some(store::plugins::PluginActionOutcome::Applied), 0)
+    );
+}
+
+#[tokio::test]
+async fn review_f462_known_root_unavailable() {
+    use api::plugins::process::action_consumer::drain_pending_actions;
+    let env = ProxyEnv::new().await;
+    let root = env.dir.path().join("offline");
+    let show = root.join("Show");
+    std::fs::create_dir_all(&show).unwrap();
+    let lib = env
+        .state
+        .store()
+        .create_library(
+            MediaKind::Tv,
+            "Offline",
+            &[root.to_str().unwrap()],
+            "everyone",
+            false,
+            &[],
+        )
+        .unwrap();
+    env.install_with_refresh_grant(true).await;
+    let other = env.dir.path().join("elsewhere");
+    std::fs::rename(&root, &other).unwrap();
+    let (st, _, _) = env
+        .send_raw(
+            Request::post(format!(
+                "/api/v1/plugins/{PLUGIN_ID}/endpoints/debug/enqueue-action"
+            ))
+            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
+            .header("content-type", "application/json")
+            .body(Body::from(
+                json!({"kind":"library_refresh","action_id":"offline",
+            "paths":[show.join("Show.S01E01.strm")]})
+                .to_string(),
+            ))
+            .unwrap(),
+        )
+        .await;
+    assert!(st.is_success());
+    assert_eq!(
+        drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap(),
+        1
+    );
+    let store = env.state.store();
+    let early = store.get_action_receipt(PLUGIN_ID, "offline").unwrap();
+    let scans = store.scan_operations_for_library(&lib.id).unwrap();
+    std::fs::rename(&other, &root).unwrap();
+    let retried = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
+    let after = store.scan_operations_for_library(&lib.id).unwrap();
+    let receipt = store.get_action_receipt(PLUGIN_ID, "offline").unwrap();
+    env.state.plugins().process_supervisor().stop_all().await;
+    assert_eq!(
+        (early.is_none(), scans.len(), retried, after.len()),
+        (true, 0, 1, 1),
+        "early={early:?} final={receipt:?}"
+    );
+    assert_eq!(after[0].targets, vec![show]);
+    assert_eq!(
+        receipt.unwrap().outcome,
+        store::plugins::PluginActionOutcome::Applied
+    );
+}
```

</details>
