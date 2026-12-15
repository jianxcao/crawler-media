# 第 26 轮下载器退役、删除结算与重放修复方案

> 实施时使用 Superpowers `executing-plans` 或 `subagent-driven-development` 逐项执行。各项先跑失败用例，验收后勾选。

**目标**　配置退役与真实在途操作互斥。切换到只读或维护状态后禁止新的前台写入。迟到的删除回执和重放请求不得修改下一次投递。

**架构**　用现有进程内下载器准入凭证覆盖实际工作的生命周期。远端核实和 SQLite 写入分阶段执行，每笔前台写入都在目标 writer 准入时检查。按删除前取得的 operation、ownership、刷流事实及 revision 结算，在 Subscribe 事务内复查重放依据。

**技术栈**　Rust、axum、Tokio blocking worker、SQLite、现有下载操作及刷流任务记录。

**依据**　审查 `92eab65fba45ef0ff3a158dab955796bee93e4b0..d2243f76`。参见 [仓库读写与锁纪律](../../../AGENTS.md#关键位置)、[ADR-0013](../../adr/0013-wasm-plugin-runtime.md)、[删除与退役互斥](2026-12-07-marker-detection-round-twenty-three-downloads.md) 及 [退役前核实未决删除](2026-12-12-marker-detection-round-twenty-five-downloads.md)。

## 共同约束

- `AGENTS.md` 第 34、35、48–50 行要求实际目标库 writer 获得后复查，前台等待预算 1 秒。准入凭证只标记在途操作。读写连接、Mutex 和事务都不能跨网络、文件访问或异步等待持有。App 和 Subscribe 保持各自的提交及恢复流程。
- 测试用 `crates/api/tests/api_suite_2.rs`。在 `crates/api/tests/download_service_remediation.rs` 登记 `#[path = "download_service_remediation/round26_retire.rs"] mod round26_retire;`。复用 `round23_retire_admission.rs`、`round23_delete_target_and_admission.rs` 的本地双下载器桩、`support/writer_hold.rs` 和 `boost_cleanup_safety/round25_recovery.rs` 的 `RecoveryEnv`。
- 通过通道控制先后顺序，先确认到达目标阶段，再改变条件并释放等待。不要以休眠猜测时序。观察 HTTP 状态、最终下载器任务、Store 及重启结果。每项在实现前后将下列过滤词换成用例名运行，通过后独立提交。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round26_ -- --test-threads=4
```

## 重点复核

| 条件 | 可观察结果 | 任务 |
| --- | --- | --- |
| 配置 DELETE 在 RPC 或写入排队时被取消 | 实际 worker 结束前同下载器仍互斥 | 1 |
| 退役已读未决意图时，插件开始移除另一任务 | 一方得到可重试冲突，无法绕过对账 | 2 |
| RPC 中途改为只读，或等 writer 时进入维护 | 未获准的写入不改变配额、归属和 pending | 3、4 |
| 重建同哈希 Torrent 后收到旧删除回执 | 新实例仍为 Owned，重放不重复投递 | 5 |
| 重放读取 Unknown 后后台已核实失败 | 不复活已清除的未确认 pending | 6 |

## 1. P2　配置删除凭证随实际工作释放

**位置**　`crates/api/src/http/downloaders/instances.rs::delete_downloader`、`crates/api/src/management/state/download_ops.rs`、`crates/api/src/http/store_wait.rs`。

- [x] 新增 `round26_cancelled_retire_keeps_exclusive_admission`。占用 App writer，使下载器 A 的退役完成远端核实并进入写入等待。通过可观察的等待信号或测试屏障确定执行已到达该阶段，再 abort 请求并等待请求 future 退出。保持 writer 阻塞，尝试在 A 开始任务操作。另测对账 RPC 本身尚未返回时取消。
- [x] 当前 handler 释放 `_delete_guard` 后，已启动的 `spawn_blocking` 仍可继续，A 的新操作却能被准入。目标为 A 拒绝新操作，B 可正常处理不依赖该 writer 的请求。释放 writer 后只允许原退役完成或按写忙结果退出。
- [x] 在 `delete_downloader` 取得独占凭证后将所有权移交给实际执行对账的闭包。保留两阶段时令成功结果带回凭证，并将它继续移入 `store_write` 的闭包直到 `complete_downloader_cleanup` 结束。若合并为一个 worker，仅在写入阶段使用 `with_foreground_store`，保留原有调度与错误响应。
- [x] 测试正常返回、请求取消、核实失败、writer 忙及 worker 无法调度。所有路径最终均释放凭证。重启后核对尚未完成的清理可恢复，再提交。

## 2. P1　插件删除也参与配置退役互斥

**位置**　`crates/api/src/download_service/plugin_command_delete.rs::execute_delete_task` 和 `resume_pending_delete_intent`。HTTP 删除已使用 `try_enter_downloader_delivery`，插件首次与重试必须覆盖同一时段。

- [x] 在 `boost_cleanup_safety/round25_recovery.rs` 增加 `round26_retirement_blocks_plugin_delete`。A 有一条待核实的删除意图和另一条已归属的活跃任务。让退役读完候选后停在第一条远端查询，再对第二条执行 `downloader.delete-task`。放行第一条后核对插件操作和第二条远端任务。反向用例让插件先进入删除 RPC，再请求退役。
- [x] 验证当前退役读完候选后仍能暂存第二条意图。退役清理会改变第二条的 revision，原 RPC 结果无法在原配置上继续核实。目标是先取得准入的一方完成，另一方明确返回可重试状态，抢占失败的插件不得写 pending 或移除远端任务。
- [x] 解析并检查授权目标后，在所有可能使用远端的分支前取得共享凭证，持有到最终结算或确定失败。取得后复读同一配置和任务，核对下载器、状态、revision 与授权范围。已完成的保留文件幂等回执不需要联机操作。未获准时通过现有插件命令失败或延迟机制明确提示重试。
- [x] 首次删除、重试仍在线、重试远端已消失、删除应答丢失及异下载器并行均需覆盖。检查退役不把仍可能在远端执行的任务变成可清理文件后提交。

## 3. P2　退役前的刷流结算复查写入准入

**位置**　`crates/api/src/download_service/reconcile_pre_delete.rs::settle_unsettled_boost_deletes_for_downloader`，参照 `reconcile.rs::run_reconcile_write` 和 `http/store_wait.rs::with_foreground_store`。

- [x] 写 `round26_retire_rechecks_write_admission`。用 `RecoveryEnv` 制造删除应答丢失，记录 pending 的 revision、状态和字节。删除配置的远端查询开始后将实例切为只读，再让查询返回不存在。另测 Subscribe writer 被占用后关闭维护闸门，再放开 writer。
- [x] 核对当前配置删除虽被拒绝，刷流记录却已改变。目标是只读返回 409、维护返回 503，配置仍在，原意图、revision 和占用均不变。覆盖保留文件与已证实文件不存在两种分支。
- [x] 在阻塞 worker 上让 `settle_deleted_boost_fact_from_intent` 使用 `with_foreground_store(state, |store| …)` 传入的 Store。外层拒绝直接映射到 `PreDeleteReconcileOutcome::AdmissionRejected`，内层保留原有 revision 冲突、写忙、其他 Store 错误处理。保留 RPC 之前的快速拒绝。
- [x] 重开闸门重试。验证仅结算一次，无法确定的远端结果继续阻止退役。运行 `round25_retire` 后提交。

## 4. P2　订阅移除远端任务后不得绕过写入准入

**位置**　`crates/api/src/http/subscriptions.rs::remove_one_task`、`mark_deleted_task_ownership` 和 `persist_removed_pending`。`remove_torrents_from_client` 使用独立 blocking worker，远端移除后新增的 ownership 与刷流结算直接使用 Store。

- [x] 写 `round26_subscription_removal_rechecks_write_admission`。准备已有归属的 Subscribe 任务，删除订阅时选择移除关联 Torrent。远端已经移除但尚未回复时切换只读，再放行响应。另测在 Subscribe writer 等待期间进入维护。
- [x] 检查修复前归属仍可写为 Deleted，结算错误只记日志且后续继续清理 pending。目标是本地拒写时保留可重试所需的记录，调用方收到失败，未完成的任务不计入成功数。
- [x] 将 `mark_deleted_task_ownership` 改为返回可传播的结果。用 `with_foreground_store` 包住结算，在上层处理拒绝和 Store 失败，停止该任务后续的 pending 清理；同一流程的 pending 变更同样经过实际 writer 准入。网络、保护检查和收集文件证据均留在实际写锁外。
- [x] 覆盖共享任务仅清 pending、正常删除、远端已删除而本地拒写后重试。验证重启后仍能据原始记录完成清理。与任务 3 共用准入错误映射，单独提交此调用路径。

## 5. P1　迟到的回执只能结算删除前的任务

**位置**　`crates/api/src/http/subscriptions.rs::finalize_deleted_task_by_hash`、`tombstone_piggybacked_submitted_ops`、`crates/api/src/http/downloaders/tasks.rs`、`crates/api/src/download_service/task_delete_boost.rs` 和 `crates/store/src/download_operations/ownership.rs`。

- [x] 写 `round26_late_delete_receipt_preserves_new_owner`。向 A 投递 H。令桩先移除原实例，释放桩内部状态锁并延迟响应。以不同幂等键和独立订阅向 A 重新投递同一 H，确认新实例、新 operation 及其 Owned 归属已落库，再放行旧回执。
- [x] 当前结算在 RPC 后按 A、H 全量读取，把新归属一并标为 Deleted。目标为只结算旧实例，第二次投递保持 Owned、任务仍在。退役 A 并切换默认下载器后，重放第二个键不应向 B 再投一次。
- [x] 在发送远端移除前构造内部 `TaskDeletionSnapshot`，包含目标下载器、规范化哈希、当时已有的 ownership 标识和 revision、复用同一实例但没有独立归属的已提交 operation，以及已暂存的刷流 task ID 和 revision。读取完成即释放快照。用这一结果在 HTTP 删除、remove-task 与订阅删除中传递目标。
- [x] 令 `finalize_deleted_task_by_hash` 消费快照。已存在的归属用 `compare_and_record_download_ownership` 比较旧 revision；需要补归属的复用记录在同一事务核对 operation 仍相符且归属仍不存在。对刷流事实只更新快照内原版本。并发变化时保留新记录并返回可恢复结果，不重新扩大到哈希下所有记录。
- [x] 覆盖原实例有多个复用投递、同一标签 revision 变化、不同下载器相同 H、重复旧回执及新刷流任务。确认旧操作确已删除时仍允许原有重投语义。运行 `round22_retire`、`round23_retire` 后提交。

## 6. P2　重放补建 pending 前核对 operation 当前状态

**位置**　`crates/store/src/subscribes/connection.rs::ensure_replayed_pending_submission_in_tx`、`crates/store/src/subscribes.rs`、`crates/api/src/admit/replay.rs` 和 `crates/api/src/http/downloaders/submission_idempotency.rs`。

- [x] 写 `round26_replay_does_not_restore_failed_pending`。用同一键取得 Unknown 的重放输入，在补建 pending 前让对账确认远端不存在并结算 Failed。先断言原 pending 已清除，再通过公开 Store 入口提交先前读取的重放输入。另在 HTTP admit 测试中用订阅准入屏障控制同样的先后顺序。
- [x] 当前旧请求会重新插入 `state=active, submitted_at=0`。目标是持久状态保持 Failed、pending 仍为空、后续合法重试不受阻。确认原正常重放仍可修复丢失 pending。
- [x] 在 Subscribe 事务内按传入 operation ID 读取当前操作，核对订阅、enclosure、活动 attempt、退役及当前状态。只允许当前 Unknown 补未确认记录，当前 Submitted 采用持久时间与哈希恢复已确认记录。失败、已退役、被替代或已回滚的操作不得补建。已有终态 pending 仍保留。
- [x] 新增明确的重放结果 `ReplayedPendingOutcome::StaleOperation`，让两处 HTTP 调用方处理过期快照，重新读取当前结果或返回重试冲突。不得基于旧结果盲目发送投递。核对所有调用点，保持对已确认且属于其他 operation 的 pending 的保护。
- [x] 验证 Unknown 转 Submitted、Unknown 转 Failed、退役后重放、同键新 attempt 和另一轮次已占用同一 enclosure。运行 `round15_pending`、`idempotency_retry` 后提交。

## 收尾验证

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 subscribe_hooks_and_admit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4
python3 scripts/with-build-lock.py cargo fmt --all -- --check
```

三份方案实施完成后，统一运行一次 `python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8`。确认无残留后台任务，临时夹具已清理，仅提交相关修改。
