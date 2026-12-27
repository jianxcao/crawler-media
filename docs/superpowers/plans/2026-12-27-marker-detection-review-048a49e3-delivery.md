# 插件动作取消、队列推进与事件等待 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 保证插件停用后没有迟到的文件替换，已删除的 Library 不阻塞其他动作，启动前等待不消耗事件投递次数。

**Architecture:** SSE 与轮询共用动作分类和回执处理。把可取消的准备阶段与必须可恢复的已提交阶段分开。投递端按当前进程的可用性和插件的持久状态作决定。

**Tech Stack:** Rust 2024、SQLite、Tokio、Unix socket、进程插件 SDK、Nextest。

**Spec:** [审查总览](2026-12-27-marker-detection-review-048a49e3-index.md)、[仓库约束](../../../AGENTS.md)、[ADR-0008](../../../docs/adr/0008-sqlite-system-of-record.md)、[ADR-0012](../../../docs/adr/0012-library-removal.md)、[进程插件 ADR](../../../docs/adr/0014-process-plugin-runtime.md)、[插件协议](../../../docs/plugins/process-plugins.md)。

## Global Constraints

- 基于 `origin/main@92eab65f...feat/marker-detection@048a49e3`。本次仅提供方案。勾选框和提交说明供后续实施，当前未改产品代码或提交。
- 先按[附录](2026-12-27-marker-detection-review-048a49e3-reproductions.md)在隔离副本应用测试，再从副本根目录运行各任务的命令。每个筛选必须命中列出的测试。通过后按[总览](2026-12-27-marker-detection-review-048a49e3-index.md)做最终验收。
- 每库一个 writer，读使用读池，取得实际 writer 后复核准入。禁止嵌套 writer。任何锁不得跨 `.await`、网络或文件 IO。跨库更新必须可恢复。
- 不加兼容层和迁移垫片。生产 Rust 文件上限 800 行，函数上限 120 行，测试文件上限 3000 行。保持现有的远程读取并发 1、间隔 500ms 和媒体信息 worker 默认 1。

## Review Focus

1. A1 在等待 Library writer 时停用插件，原视频及其版本保持不变。
2. A1 在发布和提交之间取消只清理自己创建的目标。提交后停止进程，重启只需补回执。
3. A2 已删除的首项和合法的后续项都能得到回执，重复投递不再扫描。
4. A2 已有 Applied 回执时，删库后的 ACK 重试必须保留原结果。
5. A3 恢复窗口超过五次调度仍能投递，真正发送失败时保留原有重试上限。

---

## 文件分工

- [action_consumer.rs](../../../crates/api/src/plugins/process/action_consumer.rs#L210) 负责 SSE、轮询和命令路由。在同目录下的 `action_consumer/admission.rs` 处理准入，新建 `action_consumer/receipts.rs` 处理回执保存和重放。父文件现有 772 行，提取后再加分支。
- [strm_transition.rs](../../../crates/api/src/strm_transition.rs#L565) 与 [store_wait.rs](../../../crates/api/src/http/store_wait.rs#L161) 在实际写入处复核取消。新增 `crates/api/src/strm_transition/admission.rs`，隔离调用者身份与转换流程。
- [event_delivery.rs](../../../crates/api/src/plugins/process/event_delivery.rs#L238) 和 [events_delivery.rs](../../../crates/api/src/plugins/events_delivery.rs#L690) 分别判定可投递性和结算次数。
- 测试均追加到 [process_plugin_proxy/review_efae.rs](../../../crates/api/tests/process_plugin_proxy/review_efae.rs)，通过 HTTP、SDK、真实临时文件、Store 公共接口观察结果。保留按包授信、摘要校验和管理员鉴权，不引入密钥。

### A1 · P1 · 在等待实际写入期间停用，流程仍删除本地视频

[最后一次检查](../../../crates/api/src/plugins/process/action_consumer.rs#L451) 发生在进入 `replace_with_strm` 前。后续 [注册](../../../crates/api/src/strm_transition.rs#L600)、[发布与提交](../../../crates/api/src/strm_transition.rs#L621) 和 [删除](../../../crates/api/src/strm_transition.rs#L403) 没有当前调用的取消信号。执行完再检查时，[这里](../../../crates/api/src/plugins/process/action_consumer.rs#L265) 会放弃写回执。旧测试只覆盖同一页里还没开始的动作。

**接口**　保留非插件的 `replace_with_strm` 入口。新增 `pub(crate) async fn replace_from_action(state: &ApiState, req: ReplaceWithStrmRequest, permit: ActionPermit) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError>`。`ActionPermit` 持有克隆的 `plugin_host::Invocation`、进程本次启动的存活标志和持久动作 ID。生命周期停止、换代、库撤销都必须同步使标志失效。

- [ ] **1. 先加测试。** `review048a_cancel_before_register` 占用 Library writer，直到观察到写入排队才发 HTTP 停用。待生命周期离开 Enabled 就放开 writer。检查停用成功、源文件和回执。再用现有 `after_publish`、`after_commit` 同步点增加两例，分别验证撤销与提交后恢复。

```rust
assert!(local_file.is_file() && !local_file.with_extension("strm").exists());
assert!(late.is_none());
```

- [ ] **2. 运行以下测试。** 当前新增用例显示 `local=false strm=true late outcome=None`，同页停用对照应通过。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_cancel_before_register) | test(review_efae_disable_mid_page) | test(review_efae_duplicate_action)'
```

- [ ] **3. 把取消判断带到写入点。** 在 [in_flight.rs](../../../crates/api/src/plugins/in_flight.rs#L186) 现有取消语义上，给每次 Ready 的进程关联一个独立的原子存活标志，在停止或丢失所有权时先关闭。`ActionPermit::check(&self) -> Result<(), store::StoreError>` 只读共享取消信号和标志。取实际 writer 前的异步检查仍校验 generation、包摘要、权限和目标 Library。
- [ ] **4. 组合写入准入。** 在 `http/store_wait.rs` 提取 `store_write_checked<T, F>(state: &ApiState, check: impl Fn() -> Result<(), store::StoreError> + Send + 'static, work: F) -> Result<T, Response>` 异步入口。让现有 `store_write` 传恒成功检查。把额外检查合并进已有的 [writer 准入闭包](../../../crates/store/src/writers.rs#L308)，保留可写实例、写入闸门和 1 秒预算。不要嵌套 `with_write_admission`，它会替换外层策略。持有 Library writer 时禁止读取 app.db 或等待 supervisor。
- [ ] **5. 明确恢复边界。** 注册、发布前、提交均检查许可。注册前失败交给 `TempStrmGuard`。注册后、提交前失败走 `abort_and_cleanup`，只回收文件身份和摘要都匹配的对象。清理本身不能被已取消的许可拦下。写入已提交时，沿用转换恢复协议，禁止因取消盲目回滚或重做删除。按 `plugin_id + action_id` 记录完成证据，与 Library 最终确认同事务写入，复用 `pending_strm_transitions` 存入的动作来源。确认后把待结算结果移入 Library 的持久待办，再幂等写 app.db 回执并清除待办。若需新增字段和表，在 `crates/store/src/schema/v1/library.sql` 直接定义，在 `crates/store/src/library_write/strm_transition/intent.rs` 完成同事务移交。正常非插件调用不创建待办。旧进程不得收到新 ACK。
- [ ] **6. 复跑步骤 2 与两个同步点测试。** 提交前取消不得新增删除意图。提交后重启两次应只见一次转换和一条终态回执。后续提交建议为 `fix(plugins): check action cancellation at STRM mutation boundaries`。

### A2 · P1 · 已删除的 Library 占住动作队首

[准入检查](../../../crates/api/src/plugins/process/action_consumer/admission.rs#L152) 将库消失和插件失效都判为 Denied。`process_single_action` 在查询已有回执之前返回 false，[轮询](../../../crates/api/src/plugins/process/action_consumer.rs#L162) 中止当前页，[SSE](../../../crates/api/src/plugins/process/action_consumer.rs#L688) 也会中止。SDK 只有收到 ACK 才会移除待办，因此重复轮询仍先看到同一项。[库判定](../../../crates/store/src/library_deletion/connection.rs#L158) 的成功返回 false 表示 Library 不存在或已进入移除流程。

**接口**　在 `action_consumer/admission.rs` 将 `ActionAdmission` 扩展为 `Allowed(Vec<PluginGrant>)`、`TargetRemoved`、`Denied(&'static str)`、`Retry`。只有来源本身失效才停止处理此来源。`receipts.rs` 内的 `async fn save_and_ack(state: &ApiState, source: &ReadyInstance, input: RecordPluginActionReceipt) -> Result<(), String>` 复用现有持久化与 [ack_saved](../../../crates/api/src/plugins/process/action_consumer/ack.rs#L37)。

- [ ] **1. 先加测试。** `review048a_queue` 让 A 的刷新排在 B 前面，再隐藏 A，轮询三次。除附录中的正常 B 对照外，再让 A 先取得 Applied 后丢失 ACK，删除 A 后重放同一动作，检查回执仍为 Applied。

```rust
use store::plugins::PluginActionOutcome::{Applied, Rejected};
assert_eq!(got, (Some(Rejected), Some(Applied), 1));
```

- [ ] **2. 运行命令。** 当前三次处理数都是 0，结果为 `(None, None, 0)`。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_queue) | test(review048a_control_live_queue) | test(receipt_busy_and_ack_loss_replay_saved_outcome) | test(review_976_replay_after_delete)'
```

- [ ] **3. 先校验来源，再处理单项。** 在短读快照里核对 Enabled、desired_enabled、generation 和包摘要，连同当前 spawn 的验证共同决定能否受理。来源合法后，优先重放持久回执。若无回执且目标确定消失，直接构造 Rejected，禁止走依赖已取消 Library 的 `enter_action_invocation`。返回固定的目标不可用说明，避免暴露其他库的信息。
- [ ] **4. 统一终态写入和推进。** 复核来源后用 `save_and_ack` 先写后应答，同一 ID 已有回执时始终用保存值。读忙、写忙、离线挂载、ACK 失败不得误判为永久拒绝。保留重试并允许本页其他项推进，轮询游标回到起点后能再次拾取。不可向新进程发送旧实例的 ACK。
- [ ] **5. 复跑步骤 2 及丢 ACK 后删库测试。** 预期 A 无扫描，B 恰好一次。重放不增加操作。后续提交建议为 `fix(plugins): settle removed-library actions without blocking the queue`。

### A3 · P2 · 进程尚未登记时，事件可能在首次发送前进入死信

[进程判定](../../../crates/api/src/plugins/process/supervisor.rs#L249) 对无登记项返回 false。[发送入口](../../../crates/api/src/plugins/process/event_delivery.rs#L238) 只为 Starting 和 Backoff 返回 WaitingForReady。宿主 [启动调度](../../../crates/api/src/main.rs#L195) 与 [恢复启用插件](../../../crates/api/src/job_loop.rs#L201) 存在时间差，[手动重启](../../../crates/api/src/http/plugins/process_admin.rs#L249) 也先停后启。实测用显式停进程、保留启用状态和逻辑时钟模拟这个窗口，没有测量实际开机耗时。

**接口**　在 `supervisor.rs` 新增 `pub(crate) fn delivery_state(&self, plugin_id: &str) -> DeliveryState`，一次观察返回 `Ready(ReadyInstance)`、`Waiting`、`Unavailable`。继续使用现有 `ProcessEventOutcome::WaitingForReady` 进行延期。

- [ ] **1. 先加测试。** `review048a_pre_start` 令已启用的插件暂时无进程，推进六轮投递后恢复。增加真实发送连续失败与插件永久停用的对照，前者到上限才死信，后者使用既有撤销处理。

```rust
use store::plugin_events::OutboxDeliveryStatus::{Delivered, Pending};
assert_eq!((waiting.status, waiting.attempt_count, after.status, after.attempt_count),
           (Pending, 0, Delivered, 1));
```

- [ ] **2. 运行命令。** 当前恢复前后均为 `DeadLetter, 5`，插件收到的事件为空。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_pre_start) | test(review_efae_backoff_preserves_delivery_budget) | test(review_efae_removal_before_dispatch)'
```

- [ ] **3. 划分等待和失败。** 在已核实启用、期望启用、同代且授权未撤销的前提下，无登记、启动中、重启间隙和 Backoff 统一返回 Waiting。显式的不可恢复启动错误单独标记为 Unavailable，保留错误诊断。停用、删除、换代和撤权仍走各自的终态策略。禁止把所有失败无限延期。
- [ ] **4. 沿用 [延期结算](../../../crates/api/src/plugins/events_delivery.rs#L690)。** 使用原 claim nonce 撤销本次未发出的尝试，保留定时唤醒和 Ready 通知。实际向进程发送后失败才消耗正常发送预算。投递前重新核对目标 Library 和当前进程。
- [ ] **5. 复跑步骤 2 和两个失败对照。** 延期期间尝试数为 0，恢复后仅一份有效载荷，实际连续发送失败仍有上限。后续提交建议为 `fix(plugins): defer unattempted deliveries before process registration`。
