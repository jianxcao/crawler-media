# 第 31 轮 · 插件手动运行与周期排期修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　每次已接受的手动运行保留自己的输入，周期排期不被重放和重复配置提前。

**架构**　手动运行使用独立、无 def_id 的 PluginTask Job，以 Operation ID 去重，与周期任务共享绑定并发键。周期定义的发布和首次补排在 jobs.db 一个事务完成。app.db 只在得到确认后记录已同步版本。

**技术栈**　Rust 2024、jobs::Queue、SQLite、axum、受控时钟。

**依据**　审查 `92eab65f...bdd4327f`。[Jobs](../../adr/0009-job-queue.md)、[任务合同](../../plugins/ui-and-api.md#L245-L249)、[幂等](../../plugins/ui-and-api.md#L196-L199)。两项均在隔离 SQLite 上调用仓库 Queue 的公开方法复现，按 API 生产顺序执行，未经过 HTTP。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。不嵌套实际 writer，不持锁跨 IO 或 await。保留其他类型 Job 的手动提前语义。测试固定逻辑时间。对接任务以当前分支的 cm.checkin 夹具为准。

## 复核重点

1. A、B 在首次领取前先后指定不同 Site，两份输入都执行，见任务 1。
2. 相同幂等键或入队后中断重放，仍只生成一个手动 Job，见任务 1。
3. 周期运行中追加手动运行，串行执行并保持周期载荷原样，见任务 1。
4. 新 revision、迟到的旧投影或确认前崩溃均不提前排期或退避，见任务 2。
5. 禁用或更换代次后旧任务失效，重新启用能补排，见任务 1 和 2。

## 任务 1　P1 后一次手动请求覆盖先前已接受的输入

[手动调度](../../../crates/api/src/plugins/task_ops.rs#L467-L520)调用 [ensure_scheduled_def](../../../crates/jobs/src/schedule.rs#L44-L52)，从原排队子任务取 ID，再改写 payload。两次操作都报告 dispatched。[执行器](../../../crates/api/src/plugins/tasks.rs#L208-L218)只读取最后的 input。实测用 A、B 两份输入得到同一 Job ID，领取数为 1，只有 B。

- [ ] 在 `crates/api/tests/plugin_http_ops_tasks.rs` 注册 `#[path = "plugin_http_ops_tasks/round31.rs"] mod round31;`。新文件复用 HttpEnv、带任务包和本地 PluginTaskRunner。启用周期，保存其 Job ID、payload、run_after。同一 definition_revision、不同幂等键分别 POST 两次 `/api/v1/plugins/{id}/tasks/{task}/run`，提交期间不 tick。用两次以上 tick 完成串行运行，断言如下。

```rust
assert_ne!(a["job_id"], b["job_id"]);
assert_eq!(replay_a["job_id"], a["job_id"]);
assert_eq!(after.payload, before.payload);
assert_eq!(after.run_after, before.run_after);
assert_eq!(observed_sites, [site_a, site_b]);
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 round31_manual -- --test-threads=4`，预期两个 ID 相同。站点顺序用回执按 Job ID 对应，避免依赖同时间戳排序。
- [ ] 在 `crates/jobs/src/schema.sql` 增加手动运行回执，operation_id 唯一，记录 binding_id、generation、definition_revision、输入摘要和 job_id。新建 `crates/jobs/src/plugin_manual.rs`，在 `crates/jobs/src/lib.rs` 登记模块，提供 `Queue::enqueue_plugin_manual(&self, spec: &NewPluginManualJob) -> Result<domain::JobId, JobError>`。参数包含上述身份和序列化输入。单事务校验当前 fence 与 enabled，使用 `JobIdentity::plugin_task(binding_id)`，无 def_id，继承并发键和超时。重放返回原 ID，载荷冲突拒绝。
- [ ] 修改 `crates/api/src/plugins/task_ops.rs` 的 dispatch_task_run_blocking，直接传入原 operation_id 与完整载荷。禁止修改周期子任务。`crates/api/src/plugins/tasks.rs` 的 run_task_job 对手动任务复查绑定代次、版本和状态。停用后不得让旧代次输入在新代次执行。`crates/api/src/plugins/reconcile.rs` 对入队后、操作结果写回前中断的任务按回执恢复原 job_id。
- [ ] 新增 `crates/jobs/tests/plugin_projection.rs` 测试，覆盖相同键重开、不同输入冲突、代次变化和无输入请求。重跑 API 用例及 `python3 scripts/with-build-lock.py cargo test -j4 -p jobs --test plugin_projection -- --test-threads=4`。提交 `fix(plugins): dispatch each manual operation with immutable input`。

## 任务 2　P2 同步周期配置会绕过等待时间

[同步入口](../../../crates/api/src/plugins/tasks.rs#L72-L92)在投影后调用 `ensure_scheduled_identity(0, ...)`，即使投影是重放也执行。实测周期 600 秒，1000 领取，1010 完成，下一次原定 1610。仅把 definition_revision 从 3 改为 4，执行上述流程后 run_after 为 0，1010 立即可领取。

- [ ] 在 `crates/jobs/tests/plugin_projection.rs` 复用 task_spec，写 `round31_periodic_due`。在 `crates/api/tests/plugin_http_ops_tasks/round31.rs` 写 `round31_periodic_resave`，通过 HTTP 更新相同周期以覆盖实际同步入口。用后者验证排期，前者约束首次投影即可创建任务。

```rust
assert_eq!(q.get_live_child(def).unwrap().unwrap().run_after, 1610);
assert!(q.claim(1010, 1).unwrap().is_empty());
assert_eq!(q.claim(1610, 1).unwrap().len(), 1);
```

- [ ] 用任务 1 的 Jobs 和 API 命令分别过滤 `round31_periodic`。预期单独投影没有首次任务，调用现有同步入口则后续任务提前。
- [ ] 在 `crates/jobs/src/plugin_tasks.rs` 的 project_plugin_task 中，写入有效定义和 fence 后、事务提交前，仅 enabled 且有周期且没有活动子任务时补排。对同版本重放保持幂等，旧 fence 无权调度。移除 `crates/api/src/plugins/tasks.rs` 中投影后单独的立即触发。保留排队任务 ID、run_after 和 attempt，新间隔于下一轮生效。
- [ ] 补测失败退避、运行中、清空周期、禁用再启用及投影提交后 app 确认前重启。重跑两组定向命令，确认任务 1 的手动 Job 不受影响。提交 `fix(jobs): schedule periodic plugins only when a child is missing`。
