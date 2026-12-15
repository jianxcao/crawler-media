# 第 29 轮 · 插件命令中断与投递耗尽修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项执行，以 `- [ ]` 跟踪进度。

**目标**　只读搜索被取消或进程中断后能结束，未领取就耗尽重试的命令不再永久排队。

**架构**　生产对账逻辑区分可确定没有持久副作用的宿主搜索和结果不明的写命令。Jobs 保持派发回执的幂等语义，app.db 使用同代次、同版本、同尝试的条件更新收尾。

**技术栈**　Rust 2024、jobs::Queue、SQLite、axum、现有插件集成夹具。

**依据**　静态审查 `92eab65f...fd7f5b8f`。[ADR-0009](../../adr/0009-job-queue.md)、[ADR-0013](../../adr/0013-wasm-plugin-runtime.md)、[管理操作契约](../../plugins/ui-and-api.md#L243-L252)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。不得在 Jobs writer 或 reservation 内再写 app，也不在 app writer 内对 Jobs 执行 IO。不得删除派发回执、重放不明副作用或仅靠延长重试解决。测试使用生产适配器与本地 Provider，按公开 operation、缓存与生命周期状态验收。

## 复核重点

1. 运行中的搜索被取消，迟到结果不能变为成功，见任务 1。
2. 领取后重启，搜索能结束，Plugin 能禁用，见任务 1。
3. downloader.add 等副作用不明的命令仍等待证据，见任务 1。
4. 已失败的 Job 被保留或被清理，未领取命令都应进入明确终态，见任务 2。
5. 旧回执遇到并发领取或新 revision，不得结束新尝试，见任务 2。

## 任务 1　P1 中断的 indexer.search 长期占用插件生命周期

[取消](../../../crates/store/src/plugins/staged_operations.rs#L418-L430)和[启动恢复](../../../crates/api/src/plugins/reconcile.rs#L87-L109)会使运行中的命令进入 Unknown。搜索没有 staged intent，[生产适配器](../../../crates/api/src/plugins/effect.rs#L385-L392)不提供证据，[宿主兜底](../../../crates/api/src/plugins/reconcile.rs#L439-L469)只处理下载器。结果是搜索永久等待对账，[禁用、升级和卸载](../../../crates/store/src/plugins/lifecycle.rs#L269)无法排空。

- [ ] 在 `crates/api/tests/plugin_ui_review_remediation/indexer_pages.rs` 写 `round29_interrupted_search`，沿用 Fixture.submit 和真实领取接口。分支一让 Provider 阻塞，调用取消端点，再释放搜索。分支二只 claim，重新打开同一数据目录并调用 `recover_startup`。驱动对账和禁用流程，读取公开操作状态。

```rust
assert_eq!(op["state"], "cancelled");
assert!(op.get("result").is_none_or(serde_json::Value::is_null));
assert_eq!(plugin["lifecycle"], "disabled");
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round29_interrupted -- --test-threads=4`，预期仍为 unknown。
- [ ] 在 `crates/api/src/plugins/reconcile.rs` 的 `reconcile_operation` 中，仅对 `kind == "indexer.search"`、Unknown、phase 为 `cancel-requested` 或 `worker-interrupted` 的宿主只读操作，确认原 claim 已失效且无已发布结果。以 `PluginReconciliationOutcome::ConfirmedNoEffect` 构造原有 observation，沿用 `Store::reconcile_plugin_command` 的 revision、generation、attempt 条件和冲突后重读。该结果在 `crates/store/src/plugins/reconciliation.rs` 映射为 Cancelled。不得重发搜索。
- [ ] 在 `crates/api/src/plugins/ui_indexer.rs` 的 `load_cached_search` 要求成功态才可签发候选句柄，取消或失败不能显示为成功空页。补测原搜索先成功再取消的竞争，以先完成的提交为准。
- [ ] 重跑本项及 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 plugin_commands -- --test-threads=4`。保留副作用 Unknown 和迟到证据用例。提交 `fix(plugins): settle interrupted read-only searches without replay`。

## 任务 2　P2 Jobs 已耗尽，app 仍显示命令在排队

[执行入口](../../../crates/api/src/plugins/commands.rs#L127-L150)先读 app 再领取。领取前连续失败会耗尽 Job。[Jobs 回执](../../../crates/jobs/src/plugin_operations.rs#L225-L235)对原 revision 返回 created=false，作业被清理后也不重新投递。[后台扫描](../../../crates/api/src/plugins/reconcile.rs#L318-L341)丢弃返回值，无法结束这条命令。

- [ ] 在 `crates/api/tests/plugin_commands.rs` 注册 `plugin_commands/round29_dispatch.rs`。写 `round29_dispatch_exhaustion`，用现有 submit 产生命令，关闭持有 Jobs 的测试状态，打开同一 jobs.db。参考 [Jobs 测试](../../../crates/jobs/tests/plugin_projection.rs#L301-L326) 模拟领取后、进入 app 前失败。使用相对首次可领取时刻的时间序列。

```rust
for offset in [0, 30, 90, 210, 450] {
    let now = start + offset;
    let job = q.claim(now, 1).unwrap().remove(0);
    assert_eq!(job.kind, jobs::JobKind::PluginCommand);
    q.fail_claimed(&job, now, "app unavailable").unwrap().unwrap();
}
```

- [ ] 分保留失败 Job 和通过 Queue 清理终态 Job 两组，重开后执行 `recover_startup`、`reconcile_pending`。断言 `assert_eq!(op_state(&state, &subject, id).state, PluginOperationState::Failed)`。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 round29_dispatch -- --test-threads=4`，预期仍为 Queued。
- [ ] 将 `crates/api/src/plugins/commands.rs` 的内部 `project_operation_job_with_jobs` 返回改为 `Result<jobs::PluginOperationProjection, PluginServiceError>`。保持前台和 Reconcile 原有对外返回类型，给后台命令扫描保留回执。退出函数先释放 Jobs 准入与连接。
- [ ] 在 `crates/api/src/plugins/reconcile.rs` 中，只对同一命令、sequence、generation 已存在的回执，且 job 为 Failed 或已清理时，调用新增 `Store::fail_unclaimed_plugin_command(observed: &PluginPendingCommand) -> Result<PluginOperation, StoreError>`。在 `crates/store/src/plugins/commands.rs` 原子核对 operation 和 command 两个 revision、generation、attempt、Queued/Deferred、NoEffect。命中才转 Failed、phase 设为 `dispatch-exhausted`，清 next_run_at、claim_nonce，推进版本。冲突后以后续状态为准。
- [ ] 补充并发领取、Deferred 新 revision、仍在退避和已进入 Unknown 的对照。重复扫描及重启后仍只有原派发回执。重跑上述用例和 `python3 scripts/with-build-lock.py cargo test -j4 -p jobs --test plugin_projection -- --test-threads=4`。提交 `fix(plugins): close unclaimed commands after dispatch exhaustion`。
