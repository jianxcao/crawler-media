# 第 30 轮 · 插件周期任务重复保存后提前执行修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项实施，以 `- [ ]` 跟踪进度。

**目标**　保持插件周期任务的下次执行时间及失败退避，避免每次保存定义都立即触发运行。

**架构**　Jobs 投影更新定义、版本及排队载荷。仅首次启用且没有活动子任务时安排首次运行，显式手动运行沿用已有独立 Job。

**技术栈**　Rust 2024、jobs::Queue、SQLite、受控逻辑时钟。

**依据**　审查 `92eab65f...4ba06fcc`。[Jobs](../../adr/0009-job-queue.md)、[schedule.set](../../plugins/authoring.md#L283)、[独立手动运行](../../plugins/ui-and-api.md#L247-L249)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。只改插件周期任务投影。保留其他 Job 的手动提前语义、同版本投影幂等和旧代次拒绝。不要在 app writer 内获取 Jobs writer。测试直接传时间值。

## 复核重点

1. 首次投影可立即领取。
2. 完成后相同配置新 revision 不提前下一次运行。
3. 退避期间发布新 revision 不提前重试。
4. 正在运行时重申周期不排立即后续任务。
5. 清空周期或关闭后不能被旧 revision 重新启动，重新启用可运行。

## 任务 1　P2 更新定义被当成手动触发

[schedule.set](../../../crates/api/src/plugins/effect.rs#L224-L244)保存相同配置也会[递增 definition_revision](../../../crates/store/src/plugins/tasks.rs#L88-L94)。[投影](../../../crates/jobs/src/plugin_tasks.rs#L229-L236)对每个新版本调用 `ensure_scheduled_def(..., 0, ...)`，[调度器](../../../crates/jobs/src/schedule.rs#L44-L79)将 0 解释为手动触发。若插件每轮都保存周期，可连续运行。

隔离测试在真实 Queue 上复现。周期为 600 秒，1000 领取、1010 成功，下次原为 1610。打开同一 jobs.db 重放相同版本仍为 1610，仅将版本从 3 改为 4 后立即变为 0，1010 即可再领取。

- [ ] 在 `crates/jobs/tests/plugin_projection.rs` 沿用 [现有用例](../../../crates/jobs/tests/plugin_projection.rs#L610-L639)，新增 `round30_projection_keeps_due_time`。同版本重放断言之后执行以下检查。

```rust
let update = task_spec(binding, 2, 4, true, "periodic");
assert!(q.project_plugin_task(&update).unwrap().applied);
let queued = q.get_live_child(def).unwrap().unwrap();
assert_eq!((queued.id, queued.run_after), (next.id, 1610));
assert!(q.claim(1010, 1).unwrap().is_empty());
assert_eq!(q.claim(1610, 1).unwrap().len(), 1);
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p jobs --test plugin_projection round30_projection -- --test-threads=4`，确认实际时间为 0。
- [ ] 在 `crates/jobs/src/plugin_tasks.rs` 的 `Queue::project_plugin_task` 中，于 upsert 前读取旧定义和代次，区分初次安排、从禁用或无周期恢复、切换代次与连续启用。保留 `upsert_task_def` 对排队任务载荷的更新。连续启用且存在 queued 或 running 子任务时，保留 Job ID、run_after 与 attempt。没有活动子任务才补缺，所有操作与 fence 同事务。不要修改全局 `ensure_scheduled_def` 的手动语义。
- [ ] 补测 fail_claimed 后重投影并在重开后比较原退避时间，运行中更新定义再成功时只能按周期排下一次。覆盖禁用、清空 schedule、重新启用及旧代次重放。采用已有排期不提前、下一轮起使用新间隔的规则。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p jobs --test plugin_projection -- --test-threads=4`。在 `crates/api/tests/plugin_commands.rs` 补 schedule.set 相同周期和独立手动执行对照，运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 plugin_commands -- --test-threads=4`。
- [ ] 提交 `fix(jobs): preserve scheduled plugin deadlines on definition updates`。
