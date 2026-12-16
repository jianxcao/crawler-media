# 第 31 轮 · 取消延迟声纹工作与空闲扫描修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　已取消的采样计划不再被唤醒，空闲轮询成本不随整个媒体库的大小增长。

**架构**　取消时在同一 Library 事务内撤销范围内尚未执行的延迟补采。通过可索引的待补采状态查找候选，提交时仍用最新文件版本、计划和同季进度复核。

**技术栈**　Rust 2024、SQLite、rusqlite、现有 ProbeManager 与 Store 性能夹具。

**依据**　审查 `92eab65f...bdd4327f`。[取消入口](../../../crates/api/src/http/fingerprint_settings.rs#L285-L307)、[延迟机制](../../../crates/api/src/probe_manager/analysis/adaptive_search.rs#L139-L167)、[测量约定](../../testing/storage-performance.md)。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。不改变默认媒体信息 worker 1、远程并发 1、间隔 500 ms。只用本地夹具。不能以延长轮询间隔掩盖扫描开销。原始探测结果、已发布标记及未取消的媒体信息工作必须保留。

## 复核重点

1. 整季和全局取消后，立即扫描及重启均不唤醒同范围工作，见任务 1。
2. 只取消 E02，范围外 E01 仍可补采，见任务 1。
3. 读取候选后发生取消、换源或退休，提交阶段不得重建，见任务 1 和 2。
4. 万个已结束单元且没有延迟工作，空轮询开销接近空库，见任务 2。
5. 延迟项跨多季且首批仍受阻时，后续可运行的季不会饥饿，见任务 2。

## 任务 1　P2 取消整季或全局声纹后会重新排入补采

静态审查。E01 等待 E02 初采，已以 succeeded 或 partial 保存 deferred_for_siblings。[取消目标](../../../crates/store/src/probe_tasks/fingerprint_control.rs#L527-L551)只含活动单元。取消 E02 后，[清理调度器](../../../crates/api/src/probe_manager/fingerprint_control.rs#L181-L205)立即扫描，E01 的阻塞解除，[重新创建 fingerprint_probe](../../../crates/store/src/probe_analysis/reconcile.rs#L496-L555)。即使跳过这次唤醒，后台循环仍会发现它。

- [ ] 在 `crates/store/src/probe_tasks/audit_round1_probe_tests.rs` 复用[现有 E01/E02 夹具](../../../crates/store/src/probe_tasks/audit_round1_probe_tests.rs#L346-L451)，增加 `round31_cancel_deferred`。仅取消 E02 的既有断言保持不变。为全局、整季、只取消 E01 各建独立夹具，取消后将 E02 结束，重开数据库重复验证。

```rust
let scope = FingerprintCancelScope { include_running: true, ..Default::default() };
store.cancel_fingerprint_probe_work(&scope, "manual_cancel").unwrap();
assert!(store.requeue_all_ready_deferred_seasons().unwrap().is_empty());
assert_eq!(store.requeue_deferred_season_analysis(media, 1).unwrap(), 0);
assert!(store.active_probe_unit_for_ledger(&files[0]).unwrap().is_none());
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --lib round31_cancel_deferred -- --test-threads=4`，预期唤醒集合意外包含该季。
- [ ] 在 `crates/store/src/probe_tasks/fingerprint_control.rs` 抽出取消目标选择逻辑以满足 800 行上限。新建 `crates/store/src/probe_tasks/fingerprint_control/deferred.rs` 实现 `cancel_deferred(tx: &rusqlite::Connection, scope: &FingerprintCancelScope) -> Result<usize, StoreError>`。按实际 Library、Media、季和文件匹配当前版本最新终态单元，只清除计划内待执行的 deferred_for_siblings。保留已完成的历史状态，延迟项按未运行处理。
- [ ] 在 cancel_fingerprint_probe_work 提交前执行，继续唤醒其他范围的候选。在 `crates/store/src/probe_analysis/reconcile.rs` 内确保全局和单季两条提交路径均复核该标记。加读候选后取消、重新显式提交、不同库同集、暂停后恢复和事务回滚对照。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --lib audit_round1_probe_tests -- --test-threads=4`。确认只有取消 E02 的窄范围场景仍唤醒 E01。提交 `fix(probe): revoke deferred captures within the cancellation scope`。

## 任务 2　P2 无待补采工作时每约 100 ms 扫描历史文件

[空闲循环](../../../crates/api/src/probe_manager/analysis.rs#L324-L365)没有分析键时游标为 None，[每轮](../../../crates/api/src/probe_manager/analysis.rs#L248-L259)触发[全库查找](../../../crates/store/src/probe_analysis/reconcile.rs#L561-L605)。在内存 SQLite 3.54.0 加载当前 library.sql，用同一查询和无延迟的合成 TV 历史测量，结果均为空。100、1,000、10,000 个文件分别约 11,000、109,000、1,090,000 个虚拟机步骤，查询计划从 coverage_media 全索引扫描开始。该测量仅覆盖候选 SQL，未测整机 CPU 或真实库延迟。

- [ ] 在 `crates/store/tests/perf_baseline.rs` 注册新模块 `crates/store/tests/perf_baseline/deferred.rs`。按现有 measure 方式写 `round31_deferred_idle`，100 和 10,000 个单集均已结束、无待补采。通过公开的 requeue_all_ready_deferred_seasons 观察结果与步数。只在规模造数夹具使用 relax_sync_for_scale_seed。拟定回归门槛 `assert!(large_steps <= small_steps * 2 + 1000)`，另加一条有效延迟项证明查询仍能命中。
- [ ] 运行 `python3 scripts/with-build-lock.py --exclusive cargo test -j8 -p store --test store_suite_4 round31_deferred_idle -- --test-threads=8`，预期超出门槛。
- [ ] 在 `crates/store/src/schema/v1/library.sql` 为 probe_job_units 增加 `deferred_pending INTEGER NOT NULL DEFAULT 0 CHECK(deferred_pending IN (0,1))` 和仅含待补采行的 `(file_id,file_revision,source_version) WHERE deferred_pending=1` 部分索引。在 `crates/store/src/probe_analysis.rs` 注册新模块，新增 `crates/store/src/probe_analysis/deferred.rs` 集中计算计划中是否有值为 true 的搜索项，随终态写入、计划替换、取消、退休及后继建立在同一事务维护。同步更新手工构造延迟行的测试夹具。
- [ ] 从索引候选开始查询，用稳定游标每次最多读取 64 条，跨轮推进，到末尾回绕。仅候选执行版本、JSON 与同季检查。已有延迟项被新版本或后继取代后应失效。修改 `crates/api/src/probe_manager/lifecycle.rs` 的 wake_ready_deferred_seasons 传递游标，保持单季唤醒和暂停逻辑。读池查候选，短写事务复核。
- [ ] 加入前 64 条均受阻、后续项可运行、失效标记与事务失败重启用例。重跑性能门槛与任务 1 的完整模块，确认万行空闲查询无全表扫描。提交 `perf(probe): index pending sibling captures and bound idle scans`。
