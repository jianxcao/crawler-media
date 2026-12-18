# 第 34 轮 · 插件任务调度、卸载清理与回执修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　通用取消操作不能提前触发插件任务。卸载成功后，即使 Jobs 一度繁忙，也能清理对应任务。详情页能管理全部任务并看到最近的回执。

**架构**　插件控制沿用专用入口。App 卸载事务记录需要清理的 binding_id，Jobs 侧按该 ID 幂等清理。查询按完整分页和稳定时间顺序返回。

**技术栈**　Rust 2024、SQLite、Jobs、axum、React、TypeScript。

**依据**　审查 `92eab65f...79a16d59`。[任务合同](../../plugins/ui-and-api.md#L83-L87)、[分库职责](../../plugins/ui-and-api.md#L202-L203)、[周期时间约束](../../../crates/api/tests/plugin_http_ops_tasks/round31.rs#L565-L584)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。每个任务先在公开行为边界复现失败，再实施并回归。仅提交该任务相关改动。禁止嵌套实际 writer 或跨 await 等待。不得按显示名称删除任务。只使用临时数据库与本地测试服务，保留历史 operation 和审计记录。各任务的 API 测试均用 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 plugin_http_ops_tasks -- --test-threads=4` 执行，新增测试应先失败再通过。

## 复核重点

1. 取消未来或退避中的插件周期任务不得提前触发，见任务 1。
2. 卸载时 Jobs 繁忙，重启后仍能清理旧定义，见任务 2。
3. 重新安装相同包时，迟到的清理不能误删同名新任务，见任务 2。
4. 第 51 项以后也能查看、停用，读取失败可恢复，见任务 3。
5. 同秒多个回执、跨页插入和手动运行后刷新不漏最新记录，见任务 4。

## 任务 1　P1 通用取消会提前触发插件周期任务

[通用执行](../../../crates/api/src/http/jobs.rs#L118-L124)已拒绝插件任务，[取消](../../../crates/api/src/http/jobs.rs#L381-L392)却直接取消了排队中的下一次执行。[取消后定义仍启用](../../../crates/jobs/src/store.rs#L455-L463)，[调度器](../../../crates/jobs/src/schedule.rs#L8-L26)会按 now 重新入队。独立 Queue 夹具中，1010 时完成任务，下一次应在 1610 执行，取消后调用 ensure_scheduled(1010)，实际执行时间提前到 1010。HTTP 路径由代码核对。

- [ ] 在 `crates/api/tests/plugin_http_ops_tasks/round31.rs` 增加 `round34_cancel_preserves_due`。复用 wait_for_next_run，对该定义 POST cancel，断言 `assert_err(status, &body, StatusCode::CONFLICT, "job.use_plugin_tasks")`，tick 后 `assert_eq!(current(&env), before)`。增加重试退避、普通定义和不存在 ID 对照。
- [ ] 运行共同 API 命令，确认插件取消当前返回成功且周期被提前。
- [ ] 修改 `crates/api/src/http/jobs.rs` 的 `cancel_job_blocking`，在同一 Jobs 准入内读取定义，插件定义直接返回 `plugin_task_configuration_conflict()`，其他定义沿用原取消入口。保持内部停用、重投影和卸载的专用清理路径。
- [ ] 在 `web/components/job-center.tsx`、`web/components/task-center-view.tsx` 的通用操作栏对插件周期定义隐藏无效取消操作，链接至插件任务管理。在 `web/test/activity-probe-and-scheduled.test.mjs` 覆盖普通和插件任务。
- [ ] 重跑共同 API 命令及 `python3 scripts/with-build-lock.py cargo test -j4 -p jobs --test plugin_projection -- --test-threads=4` 和 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/activity-probe-and-scheduled.test.mjs`，确认插件下次运行时间和退避均不变。
- [ ] 提交 `fix(jobs): reject generic cancellation of plugin schedules`。

## 任务 2　P2 卸载时 Jobs 繁忙会遗留任务定义

静态审查。在同一版本内安装、启用、停用带周期任务的插件，卸载时若 Jobs 写入准入超时，就会遗留任务定义。[前台卸载](../../../crates/api/src/plugins/lifecycle_ops.rs#L694-L722)和[恢复卸载](../../../crates/api/src/plugins/recovery.rs#L750-L779)在 App 事务提交后都可能跳过 Jobs 清理，或忽略删除错误。[待同步查询](../../../crates/store/src/plugins/tasks.rs#L100-L115)依赖已删除的绑定，重启后也找不到待清理的 ID。

- [ ] 在 `crates/api/tests/plugin_http_ops_tasks.rs` 新增 `round34_uninstall_busy`。临时空库中安装并启用带周期任务的插件，记下 `old_id = domain::PluginTaskBindingId::from_uuid(binding.binding_id)`，并确认该定义存在。停用插件后在独立线程占用 Jobs 准入，执行卸载并确认已成功，释放准入再重启。断言 `assert!(queue.def_for_identity(jobs::JobIdentity::plugin_task(old_id)).unwrap().is_none())`。
- [ ] 增加同包重装用例，在清理前生成同名任务，断言 `assert_ne!(old_id, new_id)`。连续两次执行恢复后，原定义消失，新定义仍在。另测 Jobs 已删除定义但 App 尚未确认时进程重启。
- [ ] 运行共同 API 命令，确认当前实现会在重启后留下原定义。
- [ ] 在 `crates/store/src/schema/v1/app.sql` 直接定义 `plugin_task_cleanup(binding_id TEXT PRIMARY KEY NOT NULL)`。在 [uninstall_plugin](../../../crates/store/src/plugins/lifecycle.rs#L435-L463) 删除绑定前，使用同一 App 事务写入本次卸载的全部 binding_id。清理记录不引用即将删除的插件行，卸载失败时一起撤销写入。
- [ ] 在 `crates/store/src/plugins/tasks.rs` 增加 `pending_plugin_task_cleanup(after: Option<uuid::Uuid>, count: usize) -> Result<Vec<uuid::Uuid>, StoreError>` 与 `acknowledge_plugin_task_cleanup(id: uuid::Uuid) -> Result<(), StoreError>`。前者走 App 读池，按 ID 稳定分页。后者仅删除已确认的单条记录。
- [ ] 在 `crates/api/src/plugins/reconcile.rs` 增加 `cleanup_plugin_tasks(state: &ApiState, ids: &[uuid::Uuid])`。按绑定 ID 调用 [delete_def](../../../crates/jobs/src/store.rs#L234-L266)，返回零行也算成功。释放 Jobs writer 后再确认 App 记录。准入、删除或确认失败均记录 warn，保留待清理项。
- [ ] 在 `crates/api/src/plugins/lifecycle_ops.rs` 和 `crates/api/src/plugins/recovery.rs` 复用上述函数即时清理。让 `recover_startup` 和 `reconcile_pending` 分批处理未完成的记录。重跑共同 API 命令，确认卸载、重启、重复清理及同包重装均通过。
- [ ] 提交 `fix(plugins): retry job cleanup after plugin uninstall`。

## 任务 3　P2 插件详情只展示前 50 项任务

静态审查。[详情读取](../../../web/components/plugins/PluginDetailView.tsx#L185-L218)丢弃[第一页](../../../web/lib/api/plugins.ts#L561-L568)的 next_cursor，但[启用流程](../../../web/lib/api/plugin-workflows.ts#L91-L117)读取全部任务。两个组件各声明 26 个不同任务时，末两项已启用但没有详情管理入口。

- [ ] 在 `web/test/plugin-ui-regressions.test.tsx` 加入 50+2 的分页响应与第二页错误。用户停用第 52 项后断言 `assert.equal(tasks[51].enabled, false)`，失败时显示可重试的加载错误。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/plugin-ui-regressions.test.tsx`，确认当前找不到第 52 项。
- [ ] 在 `web/lib/api/plugin-workflows.ts` 导出已有 `readLiveTasks(pluginId: string): Promise<Map<string, PluginTaskView>>`。详情用完整结果的 values 更新任务列表，保留请求序号保护。分页失败单独显示任务错误，避免把半页当完整列表或清空其他标签。
- [ ] 重跑测试并覆盖页面切换、重复游标和空页，确认迟到响应不会覆盖新插件。
- [ ] 提交 `fix(web): load all declared plugin tasks on the detail page`。

## 任务 4　P3 回执按随机 ID 排序，最近一次运行可能不可见

[操作 ID](../../../crates/store/src/plugins/operations.rs#L224-L230)由 UUID v4 生成。[查询](../../../crates/store/src/plugins/admin_reads.rs#L411-L427)按 ID 升序，[前端](../../../web/components/plugins/PluginDetailTabs.tsx#L391-L400)只展示前五条，用户刚触发的任务可能排在不可见的位置。

- [ ] 在 `crates/api/tests/plugin_http_ops_tasks.rs` 的游标用例增加超过 30 条回执，包括同秒操作。按实际接受顺序保存 ID，避免依赖随机 ID 的特定顺序。按接受顺序核对首条 `assert_eq!(items[0]["operation_id"], newest)`，跨页插入后检查无重复、无缺失。运行共同命令，确认现状顺序与创建时间不符。
- [ ] 在 `crates/store/src/plugins/admin_reads.rs` 的 `list_plugin_task_receipts` 改按 created_at DESC、rowid DESC 排序，保留 UUID 游标，对同一插件和任务查出游标对应的时间与行号，用严格小于取下一页。无效或跨任务游标拒绝。保留现有 task-run 的真实 job_id 映射。
- [ ] 在 `web/lib/api/plugins.ts` 给 `listPluginTaskReceipts` 增加可选 cursor，`PluginDetailView.tsx`、`PluginDetailTabs.tsx` 与 `usePluginDetailActions.ts` 维护每个任务的 next_cursor，提供更多记录入口。手动触发后从第一页刷新。
- [ ] 在 `web/test/plugin-ui-regressions.test.tsx` 检查首屏最新五条和加载更早回执。重跑任务 3 和共同命令，确保所有任务回执按时间稳定显示。
- [ ] 提交 `fix(plugins): show recent task receipts first with stable pagination`。
